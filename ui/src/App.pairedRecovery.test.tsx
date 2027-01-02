import { act, cleanup, render } from "@testing-library/react";
import { useLayoutEffect } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

if (!(window as any).__TAURI_INTERNALS__) {
  (window as any).__TAURI_INTERNALS__ = {
    invoke: async () => undefined,
    transformCallback: () => 1,
  };
}

import type { RegisteredProject, PersistedWorkspaceSession } from "./lib/types";

const native = vi.hoisted(() => ({
  registerProject: vi.fn(),
  registerRemoteProject: vi.fn(),
  listWorktrees: vi.fn(),
  describeTerminal: vi.fn(),
  spawnTerminalDetailed: vi.fn(),
  spawnTerminal: vi.fn(),
  watchDagProject: vi.fn(),
  loadSession: vi.fn(),
  pairedTerminalReattach: vi.fn(),
  saveSession: vi.fn(),
  isTauriRuntime: vi.fn(),
  retryPairedSession: vi.fn(),
  retryTerminalRemoteSession: vi.fn().mockResolvedValue({ type: "retryRemoteSessionOk" }),
  terminalStatusSubscriptions: [] as string[],
  sessionCorruptedSubscriptions: 0,
  sessionCorruptedHandler: null as null | ((backupPath: string) => void),
  sessionCorruptedGate: Promise.resolve(),
  sessionCorruptedReady: 0,
  terminalLifecycleHandler: null as null | ((event: import("./lib/types").TerminalLifecyclePayload) => void),
  terminalRemoteStatusHandler: null as null | ((status: import("./lib/types").TerminalRemoteStatus) => void),
  onTerminalRemoteStatus: null as null | ((handler: (status: import("./lib/types").TerminalRemoteStatus) => void) => Promise<() => void>),
}));
const storeObservation = vi.hoisted(() => ({ ensure: vi.fn(), state: null as import("./state/workspaceStore").WorkspaceState | null,
  persist: undefined as Parameters<typeof import("./state/workspaceStore").setLocalRecoveryPersistence>[0] }));
const fixtureEvents = vi.hoisted(() => new EventTarget());
const ownerOverride = vi.hoisted(() => ({ current: null as null | Record<string, unknown> }));
vi.mock("./lib/pairedDaemonProject", async (original) => {
  const actual = await original<typeof import("./lib/pairedDaemonProject")>();
  return { ...actual,
    createPairedDaemonProjectAdapter: (...args: Parameters<typeof actual.createPairedDaemonProjectAdapter>) =>
      ownerOverride.current ?? actual.createPairedDaemonProjectAdapter(...args),
  };
});
vi.mock("./state/workspaceStore", async (original) => {
  const actual = await original<typeof import("./state/workspaceStore")>();
  return { ...actual,
    setLocalRecoveryPersistence: (persist: Parameters<typeof actual.setLocalRecoveryPersistence>[0]) => {
      storeObservation.persist = persist;
      actual.setLocalRecoveryPersistence(persist);
      if (persist) fixtureEvents.dispatchEvent(new Event("persistence-registered"));
    },
    useWorkspaceStore: (options: Parameters<typeof actual.useWorkspaceStore>[0]) => {
      const store = actual.useWorkspaceStore(options);
      storeObservation.state = store.state;
      return { ...store, ensureSessionBackends: (...args: Parameters<typeof store.ensureSessionBackends>) => {
        storeObservation.ensure(...args);
        return store.ensureSessionBackends(...args);
      } };
    },
  };
});

vi.mock("./lib/tauri", async (importOriginal) => ({
  ...await importOriginal<typeof import("./lib/tauri")>(),
  ...native,
  getInitialProject: async () => ({ workspaceId: "local", repoRoot: "/local", gitRoot: null }),
  detectAgents: async () => [],
  listTerminalSessions: async () => [],
  listTerminalInventory: async () => [],
  ensureTerminalEvents: async () => undefined,
  onWorktreeChanged: async () => () => undefined,
  onTerminalRemoteStatus: async (handler: (status: import("./lib/types").TerminalRemoteStatus) => void) => {
    native.terminalStatusSubscriptions.push("subscribed");
    if (native.onTerminalRemoteStatus) {
      return native.onTerminalRemoteStatus(handler);
    }
    native.terminalRemoteStatusHandler = handler;
    return () => { if (native.terminalRemoteStatusHandler === handler) native.terminalRemoteStatusHandler = null; };
  },
  onTerminalLifecycle: async (handler: (event: import("./lib/types").TerminalLifecyclePayload) => void) => {
    native.terminalLifecycleHandler = handler;
    return () => { if (native.terminalLifecycleHandler === handler) native.terminalLifecycleHandler = null; };
  },
  onTerminalOutput: async () => () => undefined,
  onSessionCorrupted: async (handler: (backupPath: string) => void) => {
    native.sessionCorruptedSubscriptions += 1;
    native.sessionCorruptedHandler = handler;
    // Registration is asynchronous in the real bridge (`listen()` resolves later), so the mock
    // must not resolve eagerly either: an eager mock would hide a load that starts before the
    // listener is armed.
    await native.sessionCorruptedGate;
    return () => { if (native.sessionCorruptedHandler === handler) native.sessionCorruptedHandler = null; };
  },
  onNewTerminalTabMenu: async () => () => undefined,
  onNewWindowMenu: async () => () => undefined,
  onSplitRightMenu: async () => () => undefined,
  onCommandPaletteMenu: async () => () => undefined,
  onCloseTabMenu: async () => () => undefined,
  onSelectWorktreeMenu: async () => () => undefined,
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

vi.mock("./lib/remoteDirectories", () => ({
  listRemoteDirectories: vi.fn(async () => ({
    path: "/srv/repo", parentPath: null, homePath: "/home/ubuntu", entries: [], truncated: false,
  })),
}));

vi.mock("./lib/remoteProject", async (importOriginal) => ({
  ...await importOriginal<typeof import("./lib/remoteProject")>(),
  registerRemoteProject: native.registerRemoteProject,
}));

vi.mock("./state/pairedProjectWorktrees", async (importOriginal) => ({
  ...await importOriginal<typeof import("./state/pairedProjectWorktrees")>(),
  listPairedProjectWorktrees: async (project: RegisteredProject) => [{
    path: project.repoRoot, branch: "main", head: "HEAD", bare: false,
    detached: false, locked: null, prunable: null,
  }],
}));

vi.mock("./lib/sshHosts", async (importOriginal) => ({
  ...await importOriginal<typeof import("./lib/sshHosts")>(),
  useSshHosts: () => ({ hosts: [], loading: false, error: null, refresh: async () => [] }),
}));

vi.mock("./lib/pairedHostInventory", async (importOriginal) => ({
  ...await importOriginal<typeof import("./lib/pairedHostInventory")>(),
  pairedHostInventory: { refresh: vi.fn().mockResolvedValue(undefined) },
}));

vi.mock("./lib/terminalEvents", async (importOriginal) => ({
  ...await importOriginal<typeof import("./lib/terminalEvents")>(),
  ensureTerminalEvents: async () => undefined,
}));

vi.mock("./lib/updater", async (importOriginal) => ({
  ...await importOriginal<typeof import("./lib/updater")>(),
  subscribeUpdateStatus: () => () => undefined,
  startUpdatePolling: () => undefined,
  registerWindowCloseGuard: () => () => undefined,
  getCurrentVersion: async () => null,
}));

vi.mock("@tauri-apps/api/event", () => ({ listen: async () => () => undefined }));
vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({ isFocused: async () => true, onFocusChanged: async () => () => undefined }),
}));
vi.mock("./lib/updateToast", () => ({ initUpdateToasts: () => () => undefined }));
vi.mock("./components/SettingsDialog", () => ({ SettingsDialog: () => null }));

let triggerUnavailable: ((sessionId: string, backendSessionId: string, reason: string | null, bindingKey: string | null) => void) | null = null;
let reconnectPairedSession: ((sessionId: string) => Promise<void> | void) | null = null;
let reconnectSshSession: ((sessionId: string) => Promise<void> | void) | null = null;
let requestRecoveryAdmission: ((frontendSessionId: string, onResult: (result: import("./state/workspaceStore").LocalRecoveryAdmissionResult) => void, targetWorkspaceId?: string, takeover?: boolean) => () => void) | null = null;
const admissionCancellations = new Set<() => void>();

function nextFixtureEvent(name: string) {
  let dispose = () => {};
  let timer: ReturnType<typeof setTimeout> | undefined;
  let settled = false;
  let rejectWait!: (reason: Error) => void;
  const promise = new Promise<void>((resolve, reject) => {
    rejectWait = reject;
    const listener = () => { settled = true; dispose(); resolve(); };
    dispose = () => { clearTimeout(timer); fixtureEvents.removeEventListener(name, listener); };
    fixtureEvents.addEventListener(name, listener);
  });
  return {
    get promise() {
      if (!settled && timer === undefined) {
        timer = setTimeout(() => { dispose(); rejectWait(new Error(`Missing fixture event: ${name}`)); }, 1000);
      }
      return promise;
    },
    dispose,
  };
}

async function renderRestoredApp() {
  const ready = nextFixtureEvent("restored-split");
  try {
    let view!: ReturnType<typeof render>;
    await act(async () => { view = render(<App />); });
    await ready.promise;
    return view;
  } finally {
    ready.dispose();
  }
}

async function requestPairedAdmission(
  onResult: (result: import("./state/workspaceStore").LocalRecoveryAdmissionResult) => void,
  takeover?: boolean,
) {
  const entered = nextFixtureEvent("retry-entered");
  const original = native.retryPairedSession.getMockImplementation();
  native.retryPairedSession.mockImplementationOnce((...args: unknown[]) => {
    const result = original?.(...args);
    fixtureEvents.dispatchEvent(new Event("retry-entered"));
    return result;
  });
  try {
    let cancel = () => {};
    await act(async () => {
      cancel = requestRecoveryAdmission!("paired-session", onResult, undefined, takeover);
      await entered.promise;
    });
    return cancel;
  } finally {
    entered.dispose();
  }
}

vi.mock("./components/TerminalSplitView", () => ({
  TerminalSplitView: ({
    onBackendSessionUnavailable,
    onRefreshSessionIdentity,
    onReconnectPairedSession,
    onReconnectSshSession,
  }: {
    onBackendSessionUnavailable?: (sessionId: string, backendSessionId: string, reason: string | null, bindingKey: string | null) => void;
    onRefreshSessionIdentity?: (frontendSessionId: string, onResult: (result: import("./state/workspaceStore").LocalRecoveryAdmissionResult) => void, targetWorkspaceId?: string, takeover?: boolean) => () => void;
    onReconnectPairedSession?: (sessionId: string) => Promise<void> | void;
    onReconnectSshSession?: (sessionId: string) => Promise<void> | void;
  }) => {
    useLayoutEffect(() => {
      triggerUnavailable = onBackendSessionUnavailable ?? null;
      reconnectPairedSession = onReconnectPairedSession ?? null;
      reconnectSshSession = onReconnectSshSession ?? null;
      requestRecoveryAdmission = onRefreshSessionIdentity ? (sessionId, onResult, targetWorkspaceId, takeover) => {
        const cancel = onRefreshSessionIdentity(sessionId, onResult, targetWorkspaceId, takeover);
        admissionCancellations.add(cancel);
        return () => { admissionCancellations.delete(cancel); cancel(); };
      } : null;
      if (requestRecoveryAdmission && Object.keys(storeObservation.state?.sessions ?? {}).length > 0) {
        fixtureEvents.dispatchEvent(new Event("restored-split"));
      }
    });
    return <div data-testid="terminal-split-view" />;
  },
}));

import { App } from "./App";
import { ACTIVE_PROJECT_STORAGE_KEY, PROJECTS_STORAGE_KEY } from "./lib/storageKeys";
import { remoteHostStore } from "./state/remoteHostStore";
import { resetWorkspaceRestore } from "./state/workspaceRestore";
import { clearWorkspaceSnapshot, getWorkspaceSnapshot, setWorkspaceSnapshot, subscribeWorkspaceSnapshots } from "./state/workspaceSnapshotCache";
import { clearHmrWorkspaceState } from "./state/hmrWorkspaceState";
import { setLocalRecoveryPersistence } from "./state/workspaceStore";
import { notePaneContinuitySupport, resetPaneContinuitySupport } from "./lib/paneContinuity";

// Real paired host keys are `<relay origin>/host/<machineId>`; descriptor targets carry the bare id.
const PAIRED_HOST_ID = "https://relay.example.com/host/host-a";

const pairedProject: RegisteredProject = {
  workspaceId: `daemon:${"a".repeat(64)}`,
  repoRoot: "/srv/repo",
  gitRoot: null,
  target: { kind: "pairedDaemon", hostId: PAIRED_HOST_ID },
  remoteWorkspaceId: "remote-project",
};

describe("App paired recovery boundary", () => {
  beforeEach(() => {
    localStorage.clear();
    remoteHostStore.setState(() => ({
      hosts: {
        "host-a": { hostId: PAIRED_HOST_ID, name: "Host A", address: "127.0.0.1", transport: "relay", authStatus: "paired", online: true, generation: "1", grantScope: "machine" },
      },
      activeHostId: null, discovering: false, nativeStatus: "ready", machineFeaturesEnabled: true,
    }));
    resetWorkspaceRestore();
    clearWorkspaceSnapshot(); clearHmrWorkspaceState();
    vi.clearAllMocks();
    // Reset the shared subscription counter so an assertion on it cannot depend on test order.
    native.sessionCorruptedSubscriptions = 0;
    native.retryPairedSession.mockReset();
    native.loadSession.mockReset();
    native.saveSession.mockReset();
    storeObservation.state = null;
    storeObservation.persist = undefined;
    triggerUnavailable = null;
    reconnectPairedSession = null;
    reconnectSshSession = null;
    requestRecoveryAdmission = null;
    native.isTauriRuntime.mockReturnValue(false);
    native.registerProject.mockImplementation(async (r: { workspaceId: string; repoPath: string }) => ({
      workspaceId: r.workspaceId, repoRoot: r.repoPath, gitRoot: null,
    }));
    native.registerRemoteProject.mockResolvedValue({
      workspaceId: pairedProject.workspaceId,
      repoRoot: pairedProject.repoRoot,
      gitRoot: "/srv/repo",
      hostId: PAIRED_HOST_ID,
      hostLabel: "Host A",
    });
    native.listWorktrees.mockResolvedValue([{ path: "/local", branch: "main", head: "HEAD", bare: false, detached: false, locked: null, prunable: null }]);
    native.describeTerminal.mockReset();
    native.describeTerminal.mockResolvedValue(null);
    native.loadSession.mockResolvedValue(null);
    native.saveSession.mockResolvedValue(undefined);
    native.watchDagProject.mockImplementation(async (projectPath: string) => ({ projectPath, runs: [] }));
    native.spawnTerminal.mockResolvedValue("backend-spawned");
    native.spawnTerminalDetailed.mockResolvedValue({
      sessionId: "backend-detailed",
      daemonEpoch: "epoch-1",
      session: { sessionId: "backend-detailed", incarnation: "inc-1", cwd: "/srv/repo", cols: 80, rows: 24, running: true },
    });
    native.retryPairedSession.mockResolvedValue({
      admitted: true,
      ownerUnavailable: false,
      staleTuple: false,
      blocked: false,
      affirmativeExit: false,
    });
    native.retryTerminalRemoteSession.mockResolvedValue({ type: "retryRemoteSessionOk" });
    native.onTerminalRemoteStatus = null;
    native.terminalStatusSubscriptions = [];
    native.terminalRemoteStatusHandler = null;
    native.terminalLifecycleHandler = null;
  });

  afterEach(() => {
    for (const cancel of admissionCancellations) cancel();
    admissionCancellations.clear();
    cleanup();
    resetWorkspaceRestore();
    ownerOverride.current = null;
    resetPaneContinuitySupport();
    remoteHostStore.reset();
    clearWorkspaceSnapshot(); setLocalRecoveryPersistence(undefined); clearHmrWorkspaceState();
  });

  it("invokes zero ensureSessionBackends/spawn calls and retains proxy identity on backend-unavailable", async () => {
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([pairedProject]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, pairedProject.workspaceId);

    const persisted: PersistedWorkspaceSession = {
      version: 2,
      timestamp: Date.now(),
      activeWorkspaceId: pairedProject.workspaceId,
      workspaces: {
        [pairedProject.workspaceId]: {
          activeWorktreePath: pairedProject.repoRoot,
          workspaceId: pairedProject.workspaceId,
          repoRoot: pairedProject.repoRoot,
          target: pairedProject.target,
          remoteWorkspaceId: "remote-project",
          worktrees: [{ path: pairedProject.repoRoot, branch: "main", head: "HEAD", isMain: true, isLocked: false }],
          terminalSessions: {
            "tab-1": {
              localSessionId: "tab-1",
              backendSessionId: "paired-proxy-123",
              worktreePath: "/srv/repo",
              cwd: "/srv/repo",
              createdAt: Date.now(),
              daemonEpoch: "epoch-paired",
              incarnation: "inc-paired",
            },
          },
          layout: {
            splitMode: "none",
            primaryTabId: "tab-1",
            secondaryTabId: null,
            activeTabId: "tab-1",
            tabs: [{ id: "tab-1", label: "paired terminal", sessionId: "tab-1", kind: "terminal" }],
          },
        },
      },
    };
    native.loadSession.mockResolvedValue(persisted);

    let view!: ReturnType<typeof render>;
    view = await renderRestoredApp();

    expect(triggerUnavailable).not.toBeNull();
    await act(async () => {
      const session = storeObservation.state!.sessions["tab-1"];
      const binding = [session.backendSessionId ?? "", session.daemonEpoch ?? "", session.remoteGeneration ?? "", session.incarnation ?? ""].join(":");
      triggerUnavailable?.("tab-1", "paired-proxy-123", "owner_unavailable", binding);
    });
    expect(storeObservation.state?.sessions["tab-1"]).toMatchObject({ backendSessionId: "paired-proxy-123", incarnation: "inc-paired", backendUnavailableReason: "owner_unavailable" });
    await act(async () => { view.rerender(<App />); });
    expect(storeObservation.state?.sessions["tab-1"].backendSessionId).toBe("paired-proxy-123");
    expect(storeObservation.ensure).not.toHaveBeenCalled();
    expect(native.spawnTerminal).toHaveBeenCalledTimes(0);
    expect(native.spawnTerminalDetailed).toHaveBeenCalledTimes(0);
  });
  it("waits for a tuple-matched owner wake and cancels it after the tuple changes", async () => {
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([pairedProject]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, pairedProject.workspaceId);
    const persisted: PersistedWorkspaceSession = {
      version: 2,
      timestamp: Date.now(),
      activeWorkspaceId: pairedProject.workspaceId,
      workspaces: {
        [pairedProject.workspaceId]: {
          activeWorktreePath: pairedProject.repoRoot,
          workspaceId: pairedProject.workspaceId,
          repoRoot: pairedProject.repoRoot,
          target: pairedProject.target,
          remoteWorkspaceId: "remote-project",
          worktrees: [{ path: pairedProject.repoRoot, branch: "main", head: "HEAD", isMain: true, isLocked: false }],
          terminalSessions: {
            "paired-session": {
              localSessionId: "paired-session", backendSessionId: "paired-proxy-123",
              worktreePath: pairedProject.repoRoot, cwd: pairedProject.repoRoot, createdAt: Date.now(),
              daemonEpoch: "epoch-paired", incarnation: "inc-paired",
            },
          },
          layout: {
            splitMode: "none", primaryTabId: "tab-1", secondaryTabId: null, activeTabId: "tab-1",
            tabs: [{ id: "tab-1", label: "paired terminal", sessionId: "paired-session", kind: "terminal" }],
          },
        },
      },
    };
    native.loadSession.mockResolvedValue(persisted);
    native.retryPairedSession.mockResolvedValue({ admitted: true, ownerUnavailable: false, staleTuple: false, blocked: false, affirmativeExit: false, actorIdentity: { backendSessionId: "paired-proxy-123", daemonEpoch: "epoch-paired", incarnation: "inc-paired", generation: 1 } });
    await renderRestoredApp();
    expect(requestRecoveryAdmission).not.toBeNull();
    const outcomes: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    let current = storeObservation.state!.sessions["paired-session"];
    const cancel = await requestPairedAdmission(result => outcomes.push(result));
    expect(native.terminalStatusSubscriptions.length).toBeGreaterThan(0);
    expect(outcomes).toEqual([{ kind: "pending" }]);
    expect(native.retryPairedSession).toHaveBeenCalledWith({ backendSessionId: "paired-proxy-123", daemonEpoch: "epoch-paired", incarnation: "inc-paired" });
    expect(native.spawnTerminal).not.toHaveBeenCalled();
    expect(native.spawnTerminalDetailed).not.toHaveBeenCalled();
    expect(storeObservation.ensure).not.toHaveBeenCalled();
    await act(async () => {
      native.terminalRemoteStatusHandler?.({
        sessionId: "paired-proxy-123",
        target: { machineId: "host-a", daemonEpoch: "epoch-paired", sessionId: "paired-proxy-123" },
        descriptor: { backendSessionId: "paired-proxy-123", hostId: PAIRED_HOST_ID, target: { machineId: "host-a", daemonEpoch: "epoch-paired", sessionId: "paired-proxy-123" }, incarnation: "inc-paired", daemonEpoch: "epoch-paired" },
        generation: 2, state: "connected", failure: null, replayGap: null,
      });
    });
    expect(outcomes.at(-1)).toMatchObject({ kind: "ready", session: { backendSessionId: "paired-proxy-123", incarnation: "inc-paired", remoteGeneration: 2, remoteConnectionState: "connected" } });
    expect(storeObservation.state?.sessions["paired-session"]).toMatchObject({
      backendSessionId: "paired-proxy-123",
      incarnation: "inc-paired",
      remoteGeneration: 2,
      remoteConnectionState: "connected",
      recoveryState: null,
      backendUnavailableReason: null,
    });
    expect(native.terminalRemoteStatusHandler).toBeNull();
    outcomes.length = 0;
    native.retryPairedSession.mockClear();
    native.retryPairedSession.mockResolvedValue({ admitted: true, ownerUnavailable: false, staleTuple: false, blocked: false, affirmativeExit: false });
    const cancelOld = await requestPairedAdmission(result => outcomes.push(result));
    current = { ...current, incarnation: "inc-rebound" };
    storeObservation.state = { ...storeObservation.state!, sessions: { ...storeObservation.state!.sessions, "paired-session": current } };
    cancelOld();
    native.terminalRemoteStatusHandler?.({
      sessionId: "paired-proxy-123",
      target: { machineId: "host-a", daemonEpoch: "epoch-paired", sessionId: "paired-proxy-123" },
      descriptor: { backendSessionId: "paired-proxy-123", hostId: PAIRED_HOST_ID, target: { machineId: "host-a", daemonEpoch: "epoch-paired", sessionId: "paired-proxy-123" }, incarnation: "inc-wrong", daemonEpoch: "epoch-paired" },
      generation: 1, state: "connected", failure: null, replayGap: null,
    });
    expect(outcomes).toEqual([{ kind: "pending" }]);
    cancel();
    expect(storeObservation.ensure).not.toHaveBeenCalled();
    expect(native.spawnTerminal).not.toHaveBeenCalled();
    expect(native.spawnTerminalDetailed).not.toHaveBeenCalled();
  });
  describe("pre-receipt admission tuple", () => {
    beforeEach(async () => {
      localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([pairedProject]));
      localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, pairedProject.workspaceId);
      const persisted: PersistedWorkspaceSession = {
        version: 2, timestamp: Date.now(), activeWorkspaceId: pairedProject.workspaceId,
        workspaces: {
          [pairedProject.workspaceId]: {
            activeWorktreePath: pairedProject.repoRoot, workspaceId: pairedProject.workspaceId,
            repoRoot: pairedProject.repoRoot, target: pairedProject.target, remoteWorkspaceId: "remote-project",
            worktrees: [{ path: pairedProject.repoRoot, branch: "main", head: "HEAD", isMain: true, isLocked: false }],
            terminalSessions: {
              "paired-session": { localSessionId: "paired-session", backendSessionId: "paired-proxy-123",
                worktreePath: pairedProject.repoRoot, cwd: pairedProject.repoRoot, createdAt: Date.now(),
                daemonEpoch: "epoch-paired", incarnation: "inc-paired" },
            },
            layout: { splitMode: "none", primaryTabId: "tab-1", secondaryTabId: null, activeTabId: "tab-1",
              tabs: [{ id: "tab-1", label: "paired terminal", sessionId: "paired-session", kind: "terminal" }] },
          },
        },
      };
      native.loadSession.mockResolvedValue(persisted);
      await renderRestoredApp();
      expect(requestRecoveryAdmission).not.toBeNull();
      expect(storeObservation.state?.sessions["paired-session"]).toMatchObject({
        backendSessionId: "paired-proxy-123", daemonEpoch: "epoch-paired", incarnation: "inc-paired",
      });
    });

  it.each([
    "matching", "descriptor-session", "descriptor-epoch", "descriptor-incarnation",
    "descriptor-host", "target-machine", "target-session", "target-epoch",
    "actor-session", "actor-epoch", "actor-incarnation", "actor-generation",
  ] as const)("replays pre-receipt connected status only for a matching admission tuple: %s", async (identityCase) => {
    // Given: the retry RPC is held until a connected event has been delivered.
    let releaseAdmission!: (result: import("./lib/types").PairedSessionRetryResult) => void;
    let retryEntered!: () => void;
    const retryStarted = new Promise<void>((resolve) => { retryEntered = resolve; });
    const admission = new Promise<import("./lib/types").PairedSessionRetryResult>((resolve) => { releaseAdmission = resolve; });
    native.retryPairedSession.mockImplementation(() => { retryEntered(); return admission; });
    const requestAdmission = requestRecoveryAdmission;
    if (!requestAdmission) throw new Error("Missing recovery admission callback");
    const outcomes: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    let cancel = () => {};
    try {
      act(() => { cancel = requestAdmission("paired-session", result => outcomes.push(result)); });
      await retryStarted;
      const actorIdentity = {
        backendSessionId: identityCase === "actor-session" ? "other-session" : "paired-proxy-123",
        daemonEpoch: identityCase === "actor-epoch" ? "other-epoch" : "epoch-paired",
        incarnation: identityCase === "actor-incarnation" ? "other-incarnation" : "inc-paired",
        generation: identityCase === "actor-generation" ? 3 : 1,
      };
      const descriptor = {
        backendSessionId: identityCase === "descriptor-session" ? "other-session" : actorIdentity.backendSessionId,
        hostId: identityCase === "descriptor-host" ? "other-host" : PAIRED_HOST_ID,
        daemonEpoch: identityCase === "descriptor-epoch" ? "other-epoch" : actorIdentity.daemonEpoch,
        incarnation: identityCase === "descriptor-incarnation" ? "other-incarnation" : actorIdentity.incarnation,
        target: {
          machineId: identityCase === "target-machine" ? "other-host" : "host-a",
          daemonEpoch: identityCase === "target-epoch" ? "other-epoch" : "epoch-paired",
          // The target names the host's own session, never the proxy backend id.
          sessionId: identityCase === "target-session" ? "" : "host-session-1",
        },
      };
      const emitStatus = native.terminalRemoteStatusHandler;
      if (!emitStatus) throw new Error("Retry started without a status subscription");

      // When: connected arrives before the matching or conflicting RPC receipt.
      act(() => { emitStatus({ sessionId: "paired-proxy-123", descriptor, target: descriptor.target,
        generation: 2, state: "connected", failure: null, replayGap: null }); });
      expect(outcomes).toEqual([{ kind: "pending" }]);
      await act(async () => {
        releaseAdmission({ admitted: true, ownerUnavailable: false, staleTuple: false,
          blocked: false, affirmativeExit: false, actorIdentity });
        await admission;
      });

      // Then: only the full matching tuple can consume the buffered event as ready.
      if (identityCase === "matching") {
        expect(outcomes).toHaveLength(2);
        expect(outcomes.at(-1)).toMatchObject({ kind: "ready", session: {
          backendSessionId: "paired-proxy-123", daemonEpoch: "epoch-paired", incarnation: "inc-paired",
          remoteGeneration: 2, remoteConnectionState: "connected",
        } });
        expect(native.terminalRemoteStatusHandler).toBeNull();
      } else {
        expect(outcomes).toEqual([{ kind: "pending" }]);
        expect(native.terminalRemoteStatusHandler).not.toBeNull();
      }
      expect(native.spawnTerminal).not.toHaveBeenCalled();
      expect(native.spawnTerminalDetailed).not.toHaveBeenCalled();
      expect(storeObservation.ensure).not.toHaveBeenCalled();
    } finally {
      cancel();
    }
  }, 1000);

  it.each(["before-response", "after-response"] as const)("settles async paired blocked status %s without another retry", async (order) => {
    // Given: subscription precedes Retry, whose response is controlled independently.
    let release!: (result: import("./lib/types").PairedSessionRetryResult) => void;
    const response = new Promise<import("./lib/types").PairedSessionRetryResult>(resolve => { release = resolve; });
    native.retryPairedSession.mockReturnValue(response);
    const receipt: import("./lib/types").PairedSessionRetryResult = {
      admitted: true, ownerUnavailable: false, staleTuple: false, blocked: false, affirmativeExit: false,
      actorIdentity: { backendSessionId: "paired-proxy-123", daemonEpoch: "epoch-paired", incarnation: "inc-paired", generation: 1 },
    };
    const outcomes: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    const cancel = await requestPairedAdmission(result => outcomes.push(result));
    const emit = native.terminalRemoteStatusHandler;
    if (!emit) throw new Error("Retry started without a status subscription");
    const descriptor = { backendSessionId: "paired-proxy-123", hostId: PAIRED_HOST_ID, daemonEpoch: "epoch-paired",
      incarnation: "inc-paired", target: { machineId: "host-a", daemonEpoch: "epoch-paired", sessionId: "paired-proxy-123" } };
    try {
      if (order === "after-response") await act(async () => { release(receipt); await response; });

      // When: the current paired actor reports a recognized blocked code asynchronously.
      await act(async () => {
        emit({ sessionId: "paired-proxy-123", descriptor, generation: 1, state: "disconnected",
          failure: { kind: "disconnected", message: "PAIRED_HOST_UNAUTHORIZED" }, replayGap: null });
      });

      // Then: blocked presentation and admission retain the code immediately, not at timeout.
      expect(outcomes).toEqual([{ kind: "pending" }, { kind: "blocked", reason: "PAIRED_HOST_UNAUTHORIZED" }]);
      expect(storeObservation.state?.sessions["paired-session"]).toMatchObject({
        backendSessionId: "paired-proxy-123", daemonEpoch: "epoch-paired", incarnation: "inc-paired",
        recoveryState: { phase: "blocked", reason: "PAIRED_HOST_UNAUTHORIZED" }, reconnectLifecycle: "failed",
      });
      expect(native.terminalRemoteStatusHandler).toBeNull();
      await act(async () => {
        release(receipt); await response;
        emit({ sessionId: "paired-proxy-123", descriptor, generation: 2, state: "connected", failure: null, replayGap: null });
      });
      expect(outcomes).toHaveLength(2);
      expect(native.retryPairedSession).toHaveBeenCalledTimes(1);
      expect(native.spawnTerminal).not.toHaveBeenCalled();
      expect(native.spawnTerminalDetailed).not.toHaveBeenCalled();
    } finally { cancel(); }
  });

  it("asks for the takeover once, past the conflict it answers, and an ordinary retry never asks", async () => {
    let release!: (result: import("./lib/types").PairedSessionRetryResult) => void;
    const response = new Promise<import("./lib/types").PairedSessionRetryResult>(resolve => { release = resolve; });
    native.retryPairedSession.mockReturnValue(response);
    const outcomes: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    const cancel = await requestPairedAdmission(result => outcomes.push(result), true);
    const identity = { backendSessionId: "paired-proxy-123", daemonEpoch: "epoch-paired", incarnation: "inc-paired" };
    expect(native.retryPairedSession.mock.calls).toEqual([[{ ...identity, takeover: true }]]);
    const emit = native.terminalRemoteStatusHandler;
    if (!emit) throw new Error("Retry started without a status subscription");
    const descriptor = { ...identity, hostId: PAIRED_HOST_ID,
      target: { machineId: "host-a", daemonEpoch: "epoch-paired", sessionId: "host-session-1" } };
    const conflict = { sessionId: "paired-proxy-123", descriptor, generation: 0, state: "disconnected" as const,
      failure: { kind: "disconnected" as const, message: "CONTROL_CONFLICT", holder: "Studio", takeover: true }, replayGap: null };
    try {
      await act(async () => { emit(conflict); });
      expect(outcomes).toEqual([{ kind: "pending" }]);
      await act(async () => {
        release({ admitted: true, ownerUnavailable: false, staleTuple: false, blocked: false, affirmativeExit: false,
          actorIdentity: { ...identity, generation: 8 } });
        await response;
        emit({ ...conflict, generation: 8, state: "connected", failure: null });
      });
      expect(outcomes.at(-1)?.kind).toBe("ready");
      expect(native.retryPairedSession).toHaveBeenCalledTimes(1);
    } finally { cancel(); }

    const stop = await requestPairedAdmission(() => undefined);
    expect(native.retryPairedSession.mock.calls.at(-1)).toEqual([identity]);
    stop();
  });

  it.each(([
    "session", "descriptor-session", "descriptor-epoch", "descriptor-incarnation", "descriptor-host",
    "target-machine", "target-session", "target-epoch", "generation", "retryable", "prose", "failure-kind",
  ] as const).flatMap(eventCase => (["before-response", "after-response"] as const).map(order => [eventCase, order] as const)))("ignores foreign or retryable paired disconnected status: %s %s", async (eventCase, order) => {
    // Given: a subscribed admission with an independently controlled actor receipt.
    let release!: (result: import("./lib/types").PairedSessionRetryResult) => void;
    const response = new Promise<import("./lib/types").PairedSessionRetryResult>(resolve => { release = resolve; });
    const receipt: import("./lib/types").PairedSessionRetryResult = { admitted: true, ownerUnavailable: false, staleTuple: false,
      blocked: false, affirmativeExit: false, actorIdentity: { backendSessionId: "paired-proxy-123",
        daemonEpoch: "epoch-paired", incarnation: "inc-paired", generation: 1 } };
    native.retryPairedSession.mockReturnValue(response);
    const outcomes: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    const cancel = await requestPairedAdmission(result => outcomes.push(result));
    const emit = native.terminalRemoteStatusHandler;
    if (!emit) throw new Error("Retry started without a status subscription");
    const before = storeObservation.state?.sessions["paired-session"];
    const descriptor = {
      backendSessionId: eventCase === "descriptor-session" ? "foreign" : "paired-proxy-123",
      hostId: eventCase === "descriptor-host" ? "foreign" : PAIRED_HOST_ID,
      daemonEpoch: eventCase === "descriptor-epoch" ? "foreign" : "epoch-paired",
      incarnation: eventCase === "descriptor-incarnation" ? "foreign" : "inc-paired",
      target: { machineId: eventCase === "target-machine" ? "foreign" : "host-a",
        daemonEpoch: eventCase === "target-epoch" ? "foreign" : "epoch-paired",
        sessionId: eventCase === "target-session" ? "" : "host-session-1" },
    };
    try {
      if (order === "after-response") await act(async () => { release(receipt); await response; });
      // When: an unfenced event or ordinary transport disconnect arrives.
      await act(async () => {
        emit({ sessionId: eventCase === "session" ? "foreign" : "paired-proxy-123", descriptor,
          generation: eventCase === "generation" ? (order === "before-response" ? -1 : 0) : 1, state: "disconnected",
          failure: { kind: eventCase === "failure-kind" ? "network" : "disconnected",
            message: eventCase === "retryable" ? "PAIRED_HOST_UNAVAILABLE" : eventCase === "prose"
              ? "Transport failed: PAIRED_HOST_UNAUTHORIZED" : "PAIRED_HOST_UNAUTHORIZED" }, replayGap: null });
      });
      // Then: no blocked state or terminal admission result is produced.
      expect(outcomes).toEqual([{ kind: "pending" }]);
      expect(storeObservation.state?.sessions["paired-session"]).toEqual(before);
      expect(native.terminalRemoteStatusHandler).not.toBeNull();
      await act(async () => { release(receipt); await response; });
      expect(outcomes).toEqual([{ kind: "pending" }]);
      if (["retryable", "prose", "failure-kind"].includes(eventCase)) {
        await act(async () => {
          emit({ sessionId: "paired-proxy-123", descriptor, generation: 2, state: "connected", failure: null, replayGap: null });
        });
        expect(outcomes.at(-1)?.kind).toBe("ready");
      }
    } finally { cancel(); }
  });
  });
  it.each([
    [{ admitted: false, ownerUnavailable: false, staleTuple: false, blocked: false, affirmativeExit: true }, "resolves"],
    [{ admitted: false, ownerUnavailable: false, staleTuple: false, blocked: true, affirmativeExit: false, blockedCode: "CONTROL_CONFLICT" }, "rejects"],
  ] as const)("reconnects a paired pane through the paired owner, never the SSH helper (%#)", async (retryResult, expected) => {
    // Given: a restored paired pane that still owns its paired proxy backend.
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([pairedProject]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, pairedProject.workspaceId);
    const persisted: PersistedWorkspaceSession = {
      version: 2, timestamp: Date.now(), activeWorkspaceId: pairedProject.workspaceId,
      workspaces: {
        [pairedProject.workspaceId]: {
          activeWorktreePath: pairedProject.repoRoot, workspaceId: pairedProject.workspaceId,
          repoRoot: pairedProject.repoRoot, target: pairedProject.target, remoteWorkspaceId: "remote-project",
          worktrees: [{ path: pairedProject.repoRoot, branch: "main", head: "HEAD", isMain: true, isLocked: false }],
          terminalSessions: {
            "paired-session": { localSessionId: "paired-session", backendSessionId: "paired-proxy-123",
              worktreePath: pairedProject.repoRoot, cwd: pairedProject.repoRoot, createdAt: Date.now(),
              daemonEpoch: "epoch-paired", incarnation: "inc-paired" },
          },
          layout: { splitMode: "none", primaryTabId: "tab-1", secondaryTabId: null, activeTabId: "tab-1",
            tabs: [{ id: "tab-1", label: "paired terminal", sessionId: "paired-session", kind: "terminal" }] },
        },
      },
    };
    native.loadSession.mockResolvedValue(persisted);
    native.retryPairedSession.mockResolvedValue(retryResult);
    await renderRestoredApp();
    expect(reconnectPairedSession).not.toBeNull();
    expect(reconnectSshSession).not.toBe(reconnectPairedSession);

    // The refusal was announced before this window listened, so only the daemon still knows the holder.
    const conflict = { kind: "disconnected", message: "CONTROL_CONFLICT", holder: "Studio", takeover: true };
    const invoke = vi.spyOn((window as any).__TAURI_INTERNALS__, "invoke").mockImplementation(async (...args: unknown[]) =>
      args[0] === "cmd_terminal_remote_status"
        ? { type: "remoteSessionDetailsOk", details: null, legacyDirectSsh: false, paired: { state: "disconnected", generation: 0, failure: conflict } }
        : undefined);

    // When: the pane's Reconnect paired session action runs.
    let outcome!: { settled: "resolves" } | { settled: "rejects"; error: unknown };
    await act(async () => {
      outcome = await Promise.resolve(reconnectPairedSession!("paired-session")).then(
        () => ({ settled: "resolves" as const }),
        (error: unknown) => ({ settled: "rejects" as const, error }),
      );
    });
    invoke.mockRestore();

    // Then: the paired owner's retry ran with the pane's tuple and the SSH retry never did.
    expect(native.retryPairedSession).toHaveBeenCalledExactlyOnceWith({ backendSessionId: "paired-proxy-123", daemonEpoch: "epoch-paired", incarnation: "inc-paired" });
    expect(native.retryTerminalRemoteSession).not.toHaveBeenCalled();
    expect(outcome.settled).toBe(expected);
    if (outcome.settled === "rejects") {
      expect(outcome.error).toMatchObject({ code: "CONTROL_CONFLICT" });
      expect(storeObservation.state?.sessions["paired-session"]).toMatchObject({
        recoveryState: { phase: "blocked", reason: "CONTROL_CONFLICT" }, remoteFailure: conflict,
      });
    }
    expect(native.spawnTerminal).not.toHaveBeenCalled();
    expect(native.spawnTerminalDetailed).not.toHaveBeenCalled();
  });

  it.each([
    [{ admitted: false, ownerUnavailable: false, staleTuple: false, blocked: true, affirmativeExit: false }, "blocked"],
    [{ admitted: false, ownerUnavailable: false, staleTuple: false, blocked: false, affirmativeExit: true }, "exited"],
    [{ admitted: false, ownerUnavailable: false, staleTuple: true, blocked: false, affirmativeExit: false }, "blocked"],
    [{ admitted: false, ownerUnavailable: true, staleTuple: false, blocked: false, affirmativeExit: false }, "pending"],
  ] as const)("preserves paired non-admission outcome without spawning", async (retryResult, expected) => {
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([pairedProject]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, pairedProject.workspaceId);
    const persisted: PersistedWorkspaceSession = {
      version: 2, timestamp: Date.now(), activeWorkspaceId: pairedProject.workspaceId,
      workspaces: {
        [pairedProject.workspaceId]: {
          activeWorktreePath: pairedProject.repoRoot, workspaceId: pairedProject.workspaceId,
          repoRoot: pairedProject.repoRoot, target: pairedProject.target, remoteWorkspaceId: "remote-project",
          worktrees: [{ path: pairedProject.repoRoot, branch: "main", head: "HEAD", isMain: true, isLocked: false }],
          terminalSessions: {
            "paired-session": { localSessionId: "paired-session", backendSessionId: "paired-proxy-123",
              worktreePath: pairedProject.repoRoot, cwd: pairedProject.repoRoot, createdAt: Date.now(),
              daemonEpoch: "epoch-paired", incarnation: "inc-paired" },
          },
          layout: { splitMode: "none", primaryTabId: "tab-1", secondaryTabId: null, activeTabId: "tab-1",
            tabs: [{ id: "tab-1", label: "paired terminal", sessionId: "paired-session", kind: "terminal" }] },
        },
      },
    };
    native.loadSession.mockResolvedValue(persisted);
    native.retryPairedSession.mockResolvedValue(retryResult);
    await renderRestoredApp();
    const outcomes: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    const settled = nextFixtureEvent("admission-settled");
    try {
      await requestPairedAdmission(result => {
        outcomes.push(result);
        if (result.kind !== "pending") fixtureEvents.dispatchEvent(new Event("admission-settled"));
      });
      if (expected !== "pending") await settled.promise;
    } finally {
      settled.dispose();
    }
    expect(outcomes.at(-1)?.kind).toBe(expected);
    expect(native.spawnTerminal).not.toHaveBeenCalled();
    expect(native.spawnTerminalDetailed).not.toHaveBeenCalled();
    expect(storeObservation.ensure).not.toHaveBeenCalled();
  });
  it.each([
    ["a replaced proxy actor", { isPairedProxy: true, incarnation: "inc-after-update" }, "rebound", "inc-after-update"],
    ["the same incarnation", { isPairedProxy: true, incarnation: "inc-paired" }, "blocked", "inc-paired"],
    ["a session that is not a paired proxy", { isPairedProxy: false, incarnation: "inc-other" }, "blocked", "inc-paired"],
  ] as const)("settles a stale tuple against %s", async (_label, described, expected, incarnation) => {
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([pairedProject]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, pairedProject.workspaceId);
    native.loadSession.mockResolvedValue({
      version: 2, timestamp: Date.now(), activeWorkspaceId: pairedProject.workspaceId,
      workspaces: {
        [pairedProject.workspaceId]: {
          activeWorktreePath: pairedProject.repoRoot, workspaceId: pairedProject.workspaceId,
          repoRoot: pairedProject.repoRoot, target: pairedProject.target, remoteWorkspaceId: "remote-project",
          worktrees: [{ path: pairedProject.repoRoot, branch: "main", head: "HEAD", isMain: true, isLocked: false }],
          terminalSessions: {
            "paired-session": { localSessionId: "paired-session", backendSessionId: "paired-proxy-123",
              worktreePath: pairedProject.repoRoot, cwd: pairedProject.repoRoot, createdAt: Date.now(),
              daemonEpoch: "epoch-paired", incarnation: "inc-paired" },
          },
          layout: { splitMode: "none", primaryTabId: "tab-1", secondaryTabId: null, activeTabId: "tab-1",
            tabs: [{ id: "tab-1", label: "paired terminal", sessionId: "paired-session", kind: "terminal" }] },
        },
      },
    } satisfies PersistedWorkspaceSession);
    native.describeTerminal.mockResolvedValue({ sessionId: "paired-proxy-123", cols: 80, rows: 24, running: true, ...described });
    native.retryPairedSession.mockResolvedValue({ admitted: false, ownerUnavailable: false, staleTuple: true, blocked: false, affirmativeExit: false });
    await renderRestoredApp();
    const outcomes: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    const settled = nextFixtureEvent("admission-settled");
    try {
      await requestPairedAdmission(result => {
        outcomes.push(result);
        if (result.kind !== "pending") fixtureEvents.dispatchEvent(new Event("admission-settled"));
      });
      await act(async () => { await settled.promise; });
    } finally {
      settled.dispose();
    }
    expect(outcomes.at(-1)?.kind).toBe(expected);
    expect(storeObservation.state?.sessions["paired-session"]).toMatchObject({
      backendSessionId: "paired-proxy-123", daemonEpoch: "epoch-paired", incarnation,
    });
    expect(native.spawnTerminal).not.toHaveBeenCalled();
    expect(native.spawnTerminalDetailed).not.toHaveBeenCalled();
  });
  it.each([
    ["a replaced proxy", "inc-after-update", { targetEpoch: "epoch-target" }, "epoch-target", false],
    ["a matching proxy under a stale local epoch", "inc-before-update", { targetEpoch: "epoch-target" }, "epoch-target", false],
    ["a replaced proxy of an older daemon", "inc-after-update", {}, "epoch-before-update", false],
    ["a replaced proxy, without a takeover on Use here,", "inc-after-update", { targetEpoch: "epoch-target" }, "epoch-target", true],
  ])("adopts %s for a pane of an SSH project", async (_label, incarnation, epochs, daemonEpoch, takeover) => {
    const workspaceId = `ssh:${"b".repeat(64)}`;
    const backendSessionId = `daemon-session:${"c".repeat(64)}`;
    const target = { kind: "ssh", hostId: "ssh-host-a" } as const;
    const sshProject: RegisteredProject = { workspaceId, repoRoot: "/srv/repo", gitRoot: null, target };
    native.registerRemoteProject.mockResolvedValue({ workspaceId, repoRoot: "/srv/repo", gitRoot: "/srv/repo",
      hostId: target.hostId, hostLabel: "SSH Host A" });
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([sshProject]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, workspaceId);
    native.loadSession.mockResolvedValue({
      version: 2, timestamp: Date.now(), activeWorkspaceId: workspaceId,
      workspaces: {
        [workspaceId]: {
          activeWorktreePath: "/srv/repo", workspaceId, repoRoot: "/srv/repo", target,
          worktrees: [{ path: "/srv/repo", branch: "main", head: "HEAD", isMain: true, isLocked: false }],
          terminalSessions: {
            "ssh-session": { localSessionId: "ssh-session", backendSessionId, worktreePath: "/srv/repo", cwd: "/srv/repo",
              createdAt: Date.now(), daemonEpoch: "epoch-before-update", incarnation: "inc-before-update" },
          },
          layout: { splitMode: "none", primaryTabId: "tab-1", secondaryTabId: null, activeTabId: "tab-1",
            tabs: [{ id: "tab-1", label: "ssh terminal", sessionId: "ssh-session", kind: "terminal" }] },
        },
      },
    } satisfies PersistedWorkspaceSession);
    native.describeTerminal.mockResolvedValue({ sessionId: backendSessionId, cols: 80, rows: 24, running: true,
      isPairedProxy: true, incarnation, ...epochs });
    await renderRestoredApp();
    const outcomes: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    const settled = nextFixtureEvent("ssh-admission-settled");
    try {
      await act(async () => {
        requestRecoveryAdmission!("ssh-session", result => {
          outcomes.push(result);
          if (result.kind !== "pending") fixtureEvents.dispatchEvent(new Event("ssh-admission-settled"));
        }, undefined, takeover);
        await settled.promise;
      });
    } finally {
      settled.dispose();
    }
    expect(outcomes.map(outcome => outcome.kind)).toEqual(["pending", "rebound"]);
    expect(native.retryPairedSession).not.toHaveBeenCalled();
    expect(storeObservation.state?.sessions["ssh-session"]).toMatchObject({
      backendSessionId, daemonEpoch, incarnation,
    });
    expect(native.spawnTerminal).not.toHaveBeenCalled();
    expect(native.spawnTerminalDetailed).not.toHaveBeenCalled();
  });
  it("rejects a connected runtime status with a mismatched identity tuple", async () => {
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([pairedProject]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, pairedProject.workspaceId);
    const persisted: PersistedWorkspaceSession = {
      version: 2, timestamp: Date.now(), activeWorkspaceId: pairedProject.workspaceId,
      workspaces: {
        [pairedProject.workspaceId]: {
          activeWorktreePath: pairedProject.repoRoot, workspaceId: pairedProject.workspaceId,
          repoRoot: pairedProject.repoRoot, target: pairedProject.target, remoteWorkspaceId: "remote-project",
          worktrees: [{ path: pairedProject.repoRoot, branch: "main", head: "HEAD", isMain: true, isLocked: false }],
          terminalSessions: {
            "paired-session": { localSessionId: "paired-session", backendSessionId: "paired-proxy-123",
              worktreePath: pairedProject.repoRoot, cwd: pairedProject.repoRoot, createdAt: Date.now(),
              daemonEpoch: "epoch-paired", incarnation: "inc-paired" },
          },
          layout: { splitMode: "none", primaryTabId: "tab-1", secondaryTabId: null, activeTabId: "tab-1",
            tabs: [{ id: "tab-1", label: "paired terminal", sessionId: "paired-session", kind: "terminal" }] },
        },
      },
    };
    native.loadSession.mockResolvedValue(persisted);
    native.retryPairedSession.mockResolvedValue({ admitted: true, ownerUnavailable: false, staleTuple: false, blocked: false, affirmativeExit: false });
    // Describe returns a different daemonEpoch: stale expired or connected event must be rejected as identity_conflict
    await renderRestoredApp();
    const outcomes: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    await requestPairedAdmission(result => outcomes.push(result));
    expect(outcomes).toEqual([{ kind: "pending" }]);
    await act(async () => {
      native.terminalRemoteStatusHandler?.({
        sessionId: "paired-proxy-123", daemonEpoch: "epoch-different", incarnation: "inc-different",
        target: { hostId: PAIRED_HOST_ID, ownerId: pairedProject.workspaceId, epoch: "epoch-different", backendSessionId: "paired-proxy-123" },
        descriptor: { backendSessionId: "paired-proxy-123", target: { hostId: PAIRED_HOST_ID, ownerId: pairedProject.workspaceId, epoch: "epoch-different", backendSessionId: "paired-proxy-123" }, config: {}, clientRequestId: "request-1", remoteCursor: "0", cols: 80, rows: 24 },
        generation: 1, state: "connected", failure: null, replayGap: null,
      });
    });
    expect(outcomes).toEqual([{ kind: "pending" }]);
    expect(native.terminalRemoteStatusHandler).not.toBeNull();
  });
  it("disconnected runtime status does not resolve readiness or trigger spawn", async () => {
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([pairedProject]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, pairedProject.workspaceId);
    const persisted: PersistedWorkspaceSession = {
      version: 2, timestamp: Date.now(), activeWorkspaceId: pairedProject.workspaceId,
      workspaces: {
        [pairedProject.workspaceId]: {
          activeWorktreePath: pairedProject.repoRoot, workspaceId: pairedProject.workspaceId,
          repoRoot: pairedProject.repoRoot, target: pairedProject.target, remoteWorkspaceId: "remote-project",
          worktrees: [{ path: pairedProject.repoRoot, branch: "main", head: "HEAD", isMain: true, isLocked: false }],
          terminalSessions: {
            "paired-session": { localSessionId: "paired-session", backendSessionId: "paired-proxy-123",
              worktreePath: pairedProject.repoRoot, cwd: pairedProject.repoRoot, createdAt: Date.now(),
              daemonEpoch: "epoch-paired", incarnation: "inc-paired" },
          },
          layout: { splitMode: "none", primaryTabId: "tab-1", secondaryTabId: null, activeTabId: "tab-1",
            tabs: [{ id: "tab-1", label: "paired terminal", sessionId: "paired-session", kind: "terminal" }] },
        },
      },
    };
    native.loadSession.mockResolvedValue(persisted);
    native.retryPairedSession.mockResolvedValue({ admitted: true, ownerUnavailable: true, staleTuple: false, blocked: false, affirmativeExit: false });
    await renderRestoredApp();
    const outcomes: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    await requestPairedAdmission(result => outcomes.push(result));
    expect(outcomes).toEqual([{ kind: "pending" }]);
    await act(async () => {
      native.terminalRemoteStatusHandler?.({
        sessionId: "paired-proxy-123", daemonEpoch: "epoch-paired", incarnation: "inc-paired",
        target: { hostId: PAIRED_HOST_ID, ownerId: pairedProject.workspaceId, epoch: "epoch-paired", backendSessionId: "paired-proxy-123" },
        descriptor: { backendSessionId: "paired-proxy-123", target: { hostId: PAIRED_HOST_ID, ownerId: pairedProject.workspaceId, epoch: "epoch-paired", backendSessionId: "paired-proxy-123" }, config: {}, clientRequestId: "request-1", remoteCursor: "0", cols: 80, rows: 24 },
        generation: 1, state: "disconnected", failure: null, replayGap: null,
      });
    });
    expect(outcomes).toEqual([{ kind: "pending" }]);
    await act(async () => {
      native.terminalRemoteStatusHandler?.({
        sessionId: "paired-proxy-123", daemonEpoch: "epoch-paired", incarnation: "inc-paired",
        target: { hostId: PAIRED_HOST_ID, ownerId: pairedProject.workspaceId, epoch: "epoch-paired", backendSessionId: "paired-proxy-123" },
        descriptor: { backendSessionId: "paired-proxy-123", target: { hostId: PAIRED_HOST_ID, ownerId: pairedProject.workspaceId, epoch: "epoch-paired", backendSessionId: "paired-proxy-123" }, config: {}, clientRequestId: "request-1", remoteCursor: "0", cols: 80, rows: 24 },
        generation: 1, state: "disconnected", failure: null, replayGap: null,
      });
    });
    expect(outcomes).toEqual([{ kind: "pending" }]);
    expect(native.spawnTerminal).not.toHaveBeenCalled();
    expect(native.spawnTerminalDetailed).not.toHaveBeenCalled();
  });
  it("missing both epoch or incarnation with affirmative_exit or proxy_attached stays pending", async () => {
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([pairedProject]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, pairedProject.workspaceId);
    const persisted: PersistedWorkspaceSession = {
      version: 2, timestamp: Date.now(), activeWorkspaceId: pairedProject.workspaceId,
      workspaces: {
        [pairedProject.workspaceId]: {
          activeWorktreePath: pairedProject.repoRoot, workspaceId: pairedProject.workspaceId,
          repoRoot: pairedProject.repoRoot, target: pairedProject.target, remoteWorkspaceId: "remote-project",
          worktrees: [{ path: pairedProject.repoRoot, branch: "main", head: "HEAD", isMain: true, isLocked: false }],
          terminalSessions: {
            "paired-session": { localSessionId: "paired-session", backendSessionId: "paired-proxy-123",
              worktreePath: pairedProject.repoRoot, cwd: pairedProject.repoRoot, createdAt: Date.now(),
              daemonEpoch: "epoch-paired", incarnation: "inc-paired" },
          },
          layout: { splitMode: "none", primaryTabId: "tab-1", secondaryTabId: null, activeTabId: "tab-1",
            tabs: [{ id: "tab-1", label: "paired terminal", sessionId: "paired-session", kind: "terminal" }] },
        },
      },
    };
    native.loadSession.mockResolvedValue(persisted);
    native.retryPairedSession.mockResolvedValue({ admitted: true, ownerUnavailable: false, staleTuple: false, blocked: false, affirmativeExit: false });
    await renderRestoredApp();
    const outcomes: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    await requestPairedAdmission(result => outcomes.push(result));
    expect(outcomes).toEqual([{ kind: "pending" }]);
    await act(async () => {
      native.terminalRemoteStatusHandler?.({
        sessionId: "paired-proxy-123",
        target: { machineId: "host-a", daemonEpoch: "epoch-mismatch", sessionId: "paired-proxy-123" },
        descriptor: { backendSessionId: "paired-proxy-123", hostId: PAIRED_HOST_ID, target: { machineId: "host-a", daemonEpoch: "epoch-mismatch", sessionId: "paired-proxy-123" }, incarnation: "inc-paired", daemonEpoch: "epoch-mismatch" },
        generation: 2, state: "disconnected", failure: null, replayGap: null,
      });
    });
    expect(outcomes).toEqual([{ kind: "pending" }]);
    await act(async () => {
      native.terminalRemoteStatusHandler?.({
      sessionId: "paired-proxy-123",
      target: { hostId: PAIRED_HOST_ID, ownerId: pairedProject.workspaceId, epoch: "epoch-paired", backendSessionId: "paired-proxy-123" },
      descriptor: { backendSessionId: "paired-proxy-123", hostId: PAIRED_HOST_ID, target: { machineId: "host-a", daemonEpoch: "epoch-paired", sessionId: "paired-proxy-123" }, incarnation: "inc-paired", daemonEpoch: "epoch-paired" },
        generation: 1, state: "disconnected", failure: null, replayGap: null,
      });
    });
    expect(outcomes).toEqual([{ kind: "pending" }]);
  });
  it("does not use a paired describe query as runtime readiness", async () => {
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([pairedProject]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, pairedProject.workspaceId);
    const persisted: PersistedWorkspaceSession = {
      version: 2, timestamp: Date.now(), activeWorkspaceId: pairedProject.workspaceId,
      workspaces: {
        [pairedProject.workspaceId]: {
          activeWorktreePath: pairedProject.repoRoot, workspaceId: pairedProject.workspaceId,
          repoRoot: pairedProject.repoRoot, target: pairedProject.target, remoteWorkspaceId: "remote-project",
          worktrees: [{ path: pairedProject.repoRoot, branch: "main", head: "HEAD", isMain: true, isLocked: false }],
          terminalSessions: {
            "paired-session": { localSessionId: "paired-session", backendSessionId: "paired-proxy-123",
              worktreePath: pairedProject.repoRoot, cwd: pairedProject.repoRoot, createdAt: Date.now(),
              daemonEpoch: "epoch-paired", incarnation: "inc-paired" },
          },
          layout: { splitMode: "none", primaryTabId: "tab-1", secondaryTabId: null, activeTabId: "tab-1",
            tabs: [{ id: "tab-1", label: "paired terminal", sessionId: "paired-session", kind: "terminal" }] },
        },
      },
    };
    native.loadSession.mockResolvedValue(persisted);
    native.retryPairedSession.mockResolvedValue({ admitted: true, ownerUnavailable: false, staleTuple: false, blocked: false, affirmativeExit: false });
    await renderRestoredApp();
    const outcomes: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    await requestPairedAdmission(result => outcomes.push(result));
    expect(outcomes).toEqual([{ kind: "pending" }]);
    await act(async () => {
      native.terminalRemoteStatusHandler?.({
        sessionId: "paired-proxy-123", daemonEpoch: "epoch-paired", incarnation: "inc-paired",
        target: { hostId: PAIRED_HOST_ID, ownerId: pairedProject.workspaceId, epoch: "epoch-paired", backendSessionId: "paired-proxy-123" },
        descriptor: { backendSessionId: "paired-proxy-123", target: { hostId: PAIRED_HOST_ID, ownerId: pairedProject.workspaceId, epoch: "epoch-paired", backendSessionId: "paired-proxy-123" }, config: {}, clientRequestId: "request-1", remoteCursor: "0", cols: 80, rows: 24 },
        generation: 1, state: "disconnected", failure: null, replayGap: null,
      });
    });
    expect(outcomes).toEqual([{ kind: "pending" }]);
    expect(outcomes).toEqual([{ kind: "pending" }]);
  });
  it("cleans up timer and subscription on timeout or unmount", async () => {
    vi.useFakeTimers();
    try {
      localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([pairedProject]));
      localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, pairedProject.workspaceId);
      const persisted: PersistedWorkspaceSession = {
        version: 2, timestamp: Date.now(), activeWorkspaceId: pairedProject.workspaceId,
        workspaces: {
          [pairedProject.workspaceId]: {
            activeWorktreePath: pairedProject.repoRoot, workspaceId: pairedProject.workspaceId,
            repoRoot: pairedProject.repoRoot, target: pairedProject.target, remoteWorkspaceId: "remote-project",
            worktrees: [{ path: pairedProject.repoRoot, branch: "main", head: "HEAD", isMain: true, isLocked: false }],
            terminalSessions: {
              "paired-session": { localSessionId: "paired-session", backendSessionId: "paired-proxy-123",
                worktreePath: pairedProject.repoRoot, cwd: pairedProject.repoRoot, createdAt: Date.now(),
                daemonEpoch: "epoch-paired", incarnation: "inc-paired" },
            },
            layout: { splitMode: "none", primaryTabId: "tab-1", secondaryTabId: null, activeTabId: "tab-1",
              tabs: [{ id: "tab-1", label: "paired terminal", sessionId: "paired-session", kind: "terminal" }] },
          },
        },
      };
      native.loadSession.mockResolvedValue(persisted);
      native.retryPairedSession.mockResolvedValue({ admitted: false, ownerUnavailable: true, staleTuple: false, blocked: false, affirmativeExit: false });
      let unmount = () => {};
      unmount = (await renderRestoredApp()).unmount;
      const outcomes: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
      await requestPairedAdmission(result => outcomes.push(result));
      expect(outcomes).toEqual([{ kind: "pending" }]);
      expect(native.terminalRemoteStatusHandler).not.toBeNull();
      act(() => {
        vi.advanceTimersByTime(15000);
      });
      expect(outcomes.at(-1)).toEqual({ kind: "cancelled" });
      expect(native.terminalRemoteStatusHandler).toBeNull();
      unmount();
    } finally {
      vi.useRealTimers();
    }
  });
  it("does not start loading the session until corruption registration has completed", async () => {
    // A corrupt session file is reported by the loadSession call itself, so a listener that is only
    // *starting* when the load runs still misses the event. Registration is async in the real
    // bridge, therefore the load must wait for it to settle.
    const localProject: RegisteredProject = {
      workspaceId: "local",
      repoRoot: "/local",
      gitRoot: null,
    };
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([localProject]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "local");
    native.isTauriRuntime.mockReturnValue(true);

    // Hold registration open: nothing may load while this gate is shut.
    let releaseRegistration!: () => void;
    native.sessionCorruptedGate = new Promise<void>((resolve) => { releaseRegistration = resolve; });
    native.loadSession.mockImplementationOnce(async () => null);

    await act(async () => { render(<App />); });

    expect(native.sessionCorruptedSubscriptions).toBe(1);
    expect(native.loadSession).not.toHaveBeenCalled();

    await act(async () => {
      releaseRegistration();
      await native.sessionCorruptedGate;
    });

    expect(native.loadSession).toHaveBeenCalled();
  });

  it("rejects invalidated admission after real App loadSession and before saveSession", async () => {
    const localProject: RegisteredProject = {
      workspaceId: "local",
      repoRoot: "/local",
      gitRoot: null,
    };
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([localProject]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "local");

    let release!: (value: null) => void;
    let entered!: () => void;
    const loading = new Promise<void>((resolve) => { entered = resolve; });
    const pending = new Promise<null>((resolve) => { release = resolve; });
    const registered = nextFixtureEvent("persistence-registered");
    try {
      render(<App />);
      await registered.promise;
    } finally {
      registered.dispose();
    }
    native.loadSession.mockImplementationOnce(() => { entered(); return pending; });
    expect(storeObservation.persist).toBeDefined();
    let current = true;
    const persistPromise = storeObservation.persist!("local", storeObservation.state!, () => current);
    const rejectedPromise = expect(persistPromise).rejects.toThrow("Recovery admission cancelled");
    persistPromise.catch(() => undefined);
    await loading;
    const before = native.saveSession.mock.calls.length;
    current = false;
    release(null);
    await rejectedPromise;
    expect(native.saveSession.mock.calls.length).toBe(before);
  }, 1000);

  it("forwards local identity refresh through the real owner until persisted admission is fresh", async () => {
    const localProject: RegisteredProject = { workspaceId: "local", repoRoot: "/local", gitRoot: null };
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([localProject]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "local");
    const retained: PersistedWorkspaceSession = {
      version: 2,
      timestamp: Date.now(),
      activeWorkspaceId: "local",
      workspaces: {
        local: {
          activeWorktreePath: "/local",
          workspaceId: "local",
          repoRoot: "/local",
          worktrees: [{ path: "/local", branch: "", head: "", isMain: true, isLocked: false }],
          terminalSessions: {
            "local-session": {
              localSessionId: "local-session",
              backendSessionId: "backend-local",
              worktreePath: "/local",
              cwd: "/local",
              createdAt: Date.now(),
              daemonEpoch: "epoch-before",
              incarnation: "inc-local",
            },
          },
          layout: {
            splitMode: "none",
            primaryTabId: "local-tab",
            secondaryTabId: null,
            activeTabId: "local-tab",
            tabs: [{ id: "local-tab", label: "local terminal", sessionId: "local-session", kind: "terminal" }],
          },
        },
      },
    };
    native.loadSession.mockResolvedValue(retained);
    native.describeTerminal.mockResolvedValue({
      sessionId: "backend-local", daemonEpoch: "epoch-after", incarnation: "inc-local", running: true,
      recoveryAuthority: { status: "running", daemonEpoch: "epoch-after", incarnation: "inc-local" },
    });
    let releaseSave!: () => void;
    let saveEntered!: () => void;
    const saveStarted = new Promise<void>((resolve) => { saveEntered = resolve; });
    const savePending = new Promise<void>((resolve) => { releaseSave = resolve; });
    native.saveSession.mockImplementation(async () => { saveEntered(); await savePending; });

    await renderRestoredApp();
    expect(requestRecoveryAdmission).not.toBeNull();
    expect(storeObservation.state?.sessions["local-session"]).toMatchObject({
      backendSessionId: "backend-local", incarnation: "inc-local", daemonEpoch: "epoch-before",
      remoteConnectionState: "reconnecting",
    });

    const results: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    let resolveReady!: (result: import("./state/workspaceStore").LocalRecoveryAdmissionResult) => void;
    const readyResult = new Promise<import("./state/workspaceStore").LocalRecoveryAdmissionResult>((resolve) => { resolveReady = resolve; });
    let unsubscribe = () => {};
    act(() => {
      unsubscribe = requestRecoveryAdmission!("local-session", (result) => {
        results.push(result);
        if (result.kind === "ready") resolveReady(result);
      });
    });
    expect(results).toEqual([{ kind: "pending" }]);
    await saveStarted;
    expect(results).toEqual([{ kind: "pending" }]);
    expect(storeObservation.state?.sessions["local-session"]).toMatchObject({
      backendSessionId: "backend-local", incarnation: "inc-local", daemonEpoch: "epoch-before",
      remoteConnectionState: "reconnecting",
    });
    expect(native.saveSession.mock.calls.at(-1)?.[0].workspaces.local.terminalSessions["local-session"]).toMatchObject({
      localSessionId: "local-session", backendSessionId: "backend-local",
      incarnation: "inc-local", daemonEpoch: "epoch-after",
    });
    expect(native.spawnTerminal).not.toHaveBeenCalled();
    expect(native.spawnTerminalDetailed).not.toHaveBeenCalled();

    let ready: import("./state/workspaceStore").LocalRecoveryAdmissionResult | undefined;
    await act(async () => {
      releaseSave();
      ready = await readyResult;
    });
    expect(ready).toMatchObject({ kind: "ready", session: {
      id: "local-session", backendSessionId: "backend-local", incarnation: "inc-local", daemonEpoch: "epoch-after",
    } });
    expect(storeObservation.state?.sessions["local-session"]).toMatchObject({
      backendSessionId: "backend-local", incarnation: "inc-local", daemonEpoch: "epoch-after",
    });
    expect(native.saveSession).toHaveBeenCalled();
    expect(native.spawnTerminal).not.toHaveBeenCalled();
    expect(native.spawnTerminalDetailed).not.toHaveBeenCalled();
    unsubscribe();
  }, 1000);

  it("cancels a local recovery admission when an external daemon epoch replaces the captured epoch", async () => {
    const localProject: RegisteredProject = { workspaceId: "local", repoRoot: "/local", gitRoot: null };
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([localProject]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, "local");
    const retained: PersistedWorkspaceSession = {
      version: 2, timestamp: Date.now(), activeWorkspaceId: "local",
      workspaces: { local: {
        activeWorktreePath: "/local", workspaceId: "local", repoRoot: "/local",
        worktrees: [{ path: "/local", branch: "", head: "", isMain: true, isLocked: false }],
        terminalSessions: { "local-session": {
          localSessionId: "local-session", backendSessionId: "backend-local", worktreePath: "/local",
          cwd: "/local", createdAt: Date.now(), daemonEpoch: "epoch-before", incarnation: "inc-local",
        } },
        layout: { splitMode: "none", primaryTabId: "local-tab", secondaryTabId: null, activeTabId: "local-tab",
          tabs: [{ id: "local-tab", label: "local terminal", sessionId: "local-session", kind: "terminal" }] },
      } },
    };
    native.loadSession.mockResolvedValue(retained);
    let resolveDescribe!: (value: { sessionId: string; daemonEpoch: string; incarnation: string; running: boolean;
      recoveryAuthority: { status: "running"; daemonEpoch: string; incarnation: string } }) => void;
    const describeStarted = new Promise<void>((resolve) => {
      native.describeTerminal.mockImplementationOnce(() => new Promise((resolveResult) => {
        resolveDescribe = resolveResult;
        resolve();
      }));
    });
    await renderRestoredApp();
    const results: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    let resolveCancelled!: (result: import("./state/workspaceStore").LocalRecoveryAdmissionResult) => void;
    const cancelled = new Promise<import("./state/workspaceStore").LocalRecoveryAdmissionResult>((resolve) => {
      resolveCancelled = resolve;
    });
    let sawExternalEpoch = false;
    const unsubscribeSnapshots = subscribeWorkspaceSnapshots(() => {
      if (getWorkspaceSnapshot("local")?.sessions["local-session"]?.daemonEpoch === "epoch-external") sawExternalEpoch = true;
    });
    await act(async () => {
      requestRecoveryAdmission!("local-session", (result) => {
        results.push(result);
        if (result.kind === "cancelled") resolveCancelled(result);
      });
      await describeStarted;
    });
    await act(async () => {
      const snapshot = getWorkspaceSnapshot("local");
      expect(snapshot?.sessions["local-session"]?.daemonEpoch).toBe("epoch-before");
      setWorkspaceSnapshot("local", { ...snapshot!, sessions: { ...snapshot!.sessions,
        "local-session": { ...snapshot!.sessions["local-session"], daemonEpoch: "epoch-external" } } });
    });
    await act(async () => {
      resolveDescribe({ sessionId: "backend-local", daemonEpoch: "epoch-after", incarnation: "inc-local", running: true,
        recoveryAuthority: { status: "running", daemonEpoch: "epoch-after", incarnation: "inc-local" } });
      await cancelled;
    });
    unsubscribeSnapshots();
    expect(sawExternalEpoch).toBe(true);
    expect(results).toContainEqual({ kind: "cancelled" });
    expect(native.saveSession.mock.calls.every((call) =>
      call[0].workspaces.local.terminalSessions["local-session"]?.daemonEpoch !== "epoch-after")).toBe(true);
  });

  it("cancels cleanly without fake exit when terminal status registration rejects", async () => {
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([pairedProject]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, pairedProject.workspaceId);
    const persisted: PersistedWorkspaceSession = {
      version: 2,
      timestamp: Date.now(),
      activeWorkspaceId: pairedProject.workspaceId,
      workspaces: {
        [pairedProject.workspaceId]: {
          activeWorktreePath: pairedProject.repoRoot,
          workspaceId: pairedProject.workspaceId,
          repoRoot: pairedProject.repoRoot,
          target: pairedProject.target,
          remoteWorkspaceId: "remote-project",
          worktrees: [{ path: pairedProject.repoRoot, branch: "main", head: "HEAD", isMain: true, isLocked: false }],
          terminalSessions: {
            "paired-session": {
              localSessionId: "paired-session",
              backendSessionId: "paired-proxy-123",
              worktreePath: pairedProject.repoRoot,
              cwd: pairedProject.repoRoot,
              createdAt: Date.now(),
              daemonEpoch: "epoch-paired",
              incarnation: "inc-paired",
            },
          },
          layout: {
            splitMode: "none",
            primaryTabId: "tab-1",
            secondaryTabId: null,
            activeTabId: "tab-1",
            tabs: [{ id: "tab-1", label: "paired terminal", sessionId: "paired-session", kind: "terminal" }],
          },
        },
      },
    };
    native.loadSession.mockResolvedValue(persisted);
    native.onTerminalRemoteStatus = vi.fn().mockRejectedValue(new Error("Registration failed"));

    await renderRestoredApp();
    const outcomes: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    let resolveCancelled!: (result: import("./state/workspaceStore").LocalRecoveryAdmissionResult) => void;
    const cancelledPromise = new Promise<import("./state/workspaceStore").LocalRecoveryAdmissionResult>((resolve) => {
      resolveCancelled = resolve;
    });
    const unsubscribe = requestRecoveryAdmission!("paired-session", (result) => {
      outcomes.push(result);
      if (result.kind === "cancelled") {
        resolveCancelled(result);
      }
    });

    await cancelledPromise;

    expect(outcomes).toEqual([{ kind: "pending" }, { kind: "cancelled" }]);
    expect(outcomes.every((o) => o.kind !== "exited")).toBe(true);
    expect(native.spawnTerminal).not.toHaveBeenCalled();
    expect(native.spawnTerminalDetailed).not.toHaveBeenCalled();
    unsubscribe();
  });

  it("preserves pending on disconnected runtime status", async () => {
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([pairedProject]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, pairedProject.workspaceId);
    const persisted: PersistedWorkspaceSession = {
      version: 2,
      timestamp: Date.now(),
      activeWorkspaceId: pairedProject.workspaceId,
      workspaces: {
        [pairedProject.workspaceId]: {
          activeWorktreePath: pairedProject.repoRoot,
          workspaceId: pairedProject.workspaceId,
          repoRoot: pairedProject.repoRoot,
          target: pairedProject.target,
          remoteWorkspaceId: "remote-project",
          worktrees: [{ path: pairedProject.repoRoot, branch: "main", head: "HEAD", isMain: true, isLocked: false }],
          terminalSessions: {
            "paired-session": {
              localSessionId: "paired-session",
              backendSessionId: "paired-proxy-123",
              worktreePath: pairedProject.repoRoot,
              cwd: pairedProject.repoRoot,
              createdAt: Date.now(),
              daemonEpoch: "epoch-paired",
              incarnation: "inc-paired",
            },
          },
          layout: {
            splitMode: "none",
            primaryTabId: "tab-1",
            secondaryTabId: null,
            activeTabId: "tab-1",
            tabs: [{ id: "tab-1", label: "paired terminal", sessionId: "paired-session", kind: "terminal" }],
          },
        },
      },
    };
    native.loadSession.mockResolvedValue(persisted);
    native.retryPairedSession.mockResolvedValue({ admitted: true, ownerUnavailable: false, staleTuple: false, blocked: false, affirmativeExit: false });

    await renderRestoredApp();
    const outcomes: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    await requestPairedAdmission(result => outcomes.push(result));
    expect(outcomes).toEqual([{ kind: "pending" }]);

    await act(async () => {
      native.terminalRemoteStatusHandler?.({
        sessionId: "paired-proxy-123", daemonEpoch: "epoch-paired", incarnation: "inc-paired",
        target: { kind: "pairedDaemon", hostId: PAIRED_HOST_ID },
        generation: 1, state: "disconnected", failure: null, replayGap: null,
      });
    });

    expect(outcomes).toEqual([{ kind: "pending" }]);
    expect(outcomes.some((o) => o.kind === "ready")).toBe(false);
  });

  it.each(["SESSION_NOT_FOUND", "STALE_EPOCH", "SESSION_EXPIRED"] as const)(
    "transitions paired pane to REMOTE_SESSION_GONE instead of blocked when retry reports %s",
    async (goneCode) => {
      localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([pairedProject]));
      localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, pairedProject.workspaceId);
      notePaneContinuitySupport(PAIRED_HOST_ID, []);
      const persisted: PersistedWorkspaceSession = {
        version: 2, timestamp: Date.now(), activeWorkspaceId: pairedProject.workspaceId,
        workspaces: {
          [pairedProject.workspaceId]: {
            activeWorktreePath: pairedProject.repoRoot, workspaceId: pairedProject.workspaceId,
            repoRoot: pairedProject.repoRoot, target: pairedProject.target, remoteWorkspaceId: "remote-project",
            worktrees: [{ path: pairedProject.repoRoot, branch: "main", head: "HEAD", isMain: true, isLocked: false }],
            terminalSessions: {
              "paired-session": {
                localSessionId: "paired-session", backendSessionId: "paired-proxy-123",
                worktreePath: pairedProject.repoRoot, cwd: pairedProject.repoRoot, createdAt: Date.now(),
                daemonEpoch: "epoch-paired", incarnation: "inc-paired",
              },
            },
            layout: {
              splitMode: "none", primaryTabId: "tab-1", secondaryTabId: null, activeTabId: "tab-1",
              tabs: [{ id: "tab-1", label: "paired terminal", sessionId: "paired-session", kind: "terminal" }],
            },
          },
        },
      };
      native.loadSession.mockResolvedValue(persisted);
      native.retryPairedSession.mockResolvedValue({
        admitted: false, ownerUnavailable: false, staleTuple: false, blocked: true,
        affirmativeExit: false, blockedCode: goneCode, actorIdentity: null,
      });
      await renderRestoredApp();
      const outcomes: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
      const settled = nextFixtureEvent("gone-settled");
      try {
        await requestPairedAdmission((result) => {
          outcomes.push(result);
          if (result.kind !== "pending") fixtureEvents.dispatchEvent(new Event("gone-settled"));
        });
        await act(async () => { await settled.promise; });
      } finally {
        settled.dispose();
      }
      expect(outcomes.at(-1)).toEqual({ kind: "exited" });
      expect(storeObservation.state?.sessions["paired-session"]).toMatchObject({
        backendUnavailableReason: "remote_session_gone",
        lifecycle: "exited",
      });
      expect(storeObservation.state?.sessions["paired-session"].backendSessionId).toMatch(/^standby:/);
    },
  );

  it("transitions paired pane to REMOTE_SESSION_GONE on expired status with SESSION_NOT_FOUND at generation 0", async () => {
    notePaneContinuitySupport(PAIRED_HOST_ID, []);
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([pairedProject]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, pairedProject.workspaceId);
    const persisted: PersistedWorkspaceSession = {
      version: 2, timestamp: Date.now(), activeWorkspaceId: pairedProject.workspaceId,
      workspaces: {
        [pairedProject.workspaceId]: {
          activeWorktreePath: pairedProject.repoRoot, workspaceId: pairedProject.workspaceId,
          repoRoot: pairedProject.repoRoot, target: pairedProject.target, remoteWorkspaceId: "remote-project",
          worktrees: [{ path: pairedProject.repoRoot, branch: "main", head: "HEAD", isMain: true, isLocked: false }],
          terminalSessions: {
            "paired-session": {
              localSessionId: "paired-session", backendSessionId: "paired-proxy-123",
              worktreePath: pairedProject.repoRoot, cwd: pairedProject.repoRoot, createdAt: Date.now(),
              daemonEpoch: "epoch-paired", incarnation: "inc-paired",
            },
          },
          layout: {
            splitMode: "none", primaryTabId: "tab-1", secondaryTabId: null, activeTabId: "tab-1",
            tabs: [{ id: "tab-1", label: "paired terminal", sessionId: "paired-session", kind: "terminal" }],
          },
        },
      },
    };
    native.loadSession.mockResolvedValue(persisted);
    native.retryPairedSession.mockResolvedValue({
      admitted: true, ownerUnavailable: false, staleTuple: false, blocked: false, affirmativeExit: false,
      actorIdentity: { backendSessionId: "paired-proxy-123", daemonEpoch: "epoch-paired", incarnation: "inc-paired", generation: 1 },
    });
    await renderRestoredApp();
    const outcomes: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    await requestPairedAdmission((result) => outcomes.push(result));
    await act(async () => {
      native.terminalRemoteStatusHandler?.({
        sessionId: "paired-proxy-123",
        descriptor: {
          backendSessionId: "paired-proxy-123",
          hostId: PAIRED_HOST_ID,
          daemonEpoch: "epoch-paired",
          incarnation: "inc-paired",
          target: { machineId: "host-a", daemonEpoch: "epoch-paired", sessionId: "host-session-1" },
        },
        generation: 0,
        state: "expired",
        failure: { kind: "expired", message: "SESSION_NOT_FOUND" },
        replayGap: null,
      });
    });
    expect(outcomes.at(-1)).toEqual({ kind: "exited" });
    expect(storeObservation.state?.sessions["paired-session"]).toMatchObject({
      backendUnavailableReason: "remote_session_gone",
      lifecycle: "exited",
    });
  });

  it("moves the pane to the session its owner restored it as, without spawning", async () => {
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([pairedProject]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, pairedProject.workspaceId);
    const persisted: PersistedWorkspaceSession = {
      version: 2, timestamp: Date.now(), activeWorkspaceId: pairedProject.workspaceId,
      workspaces: {
        [pairedProject.workspaceId]: {
          activeWorktreePath: pairedProject.repoRoot, workspaceId: pairedProject.workspaceId,
          repoRoot: pairedProject.repoRoot, target: pairedProject.target, remoteWorkspaceId: "remote-project",
          worktrees: [{ path: pairedProject.repoRoot, branch: "main", head: "HEAD", isMain: true, isLocked: false }],
          terminalSessions: {
            "paired-session": {
              localSessionId: "paired-session", backendSessionId: "paired-proxy-123",
              worktreePath: pairedProject.repoRoot, cwd: pairedProject.repoRoot, createdAt: Date.now(),
              daemonEpoch: "epoch-paired", incarnation: "inc-paired",
            },
          },
          layout: {
            splitMode: "none", primaryTabId: "tab-1", secondaryTabId: null, activeTabId: "tab-1",
            tabs: [{ id: "tab-1", label: "paired terminal", sessionId: "paired-session", kind: "terminal" }],
          },
        },
      },
    };
    native.loadSession.mockResolvedValue(persisted);
    native.retryPairedSession.mockResolvedValue({
      admitted: true, ownerUnavailable: false, staleTuple: false, blocked: false, affirmativeExit: false,
      actorIdentity: { backendSessionId: "paired-proxy-123", daemonEpoch: "epoch-paired", incarnation: "inc-paired", generation: 1 },
    });
    native.pairedTerminalReattach.mockResolvedValue("paired-proxy-456");
    await renderRestoredApp();
    // The store keys hosts by hostId; the owner is only asked when it is found under that key.
    remoteHostStore.setState((state) => ({ ...state, hosts: { [PAIRED_HOST_ID]: state.hosts["host-a"]! } }));
    notePaneContinuitySupport(PAIRED_HOST_ID, ["paneContinuityV1"]);
    ownerOverride.current = {
      context: { hostId: PAIRED_HOST_ID, generation: "1" },
      capabilities: async () => ({}),
      sessions: async () => ({ sessions: [{
        target: { machineId: "host-a", daemonEpoch: "epoch-next", sessionId: "host-session-2" },
        cwd: pairedProject.repoRoot, running: true,
        continuity: { state: "restored", owned: true, recoveredFrom: "host-session-1" },
      }] }),
      session: async () => ({ status: "expired" }),
    };
    const outcomes: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    await requestPairedAdmission((result) => {
      outcomes.push(result);
      if (result.kind !== "pending") fixtureEvents.dispatchEvent(new Event("rebound-settled"));
    });
    const settled = nextFixtureEvent("rebound-settled");
    try {
      await act(async () => {
        native.terminalRemoteStatusHandler?.({
          sessionId: "paired-proxy-123",
          descriptor: {
            backendSessionId: "paired-proxy-123", hostId: PAIRED_HOST_ID,
            daemonEpoch: "epoch-paired", incarnation: "inc-paired",
            target: { machineId: "host-a", daemonEpoch: "epoch-paired", sessionId: "host-session-1" },
          },
          generation: 0, state: "expired",
          failure: { kind: "expired", message: "SESSION_NOT_FOUND" }, replayGap: null,
        });
        await settled.promise;
      });
    } finally {
      settled.dispose();
    }
    expect(outcomes.at(-1)).toEqual({ kind: "rebound" });
    expect(storeObservation.state?.sessions["paired-session"]).toMatchObject({
      backendSessionId: "paired-proxy-456", ownerSessionId: "host-session-2", daemonEpoch: "epoch-next",
    });
    expect(native.spawnTerminal).not.toHaveBeenCalled();
    expect(native.spawnTerminalDetailed).not.toHaveBeenCalled();
  });

  it("carries a Use here press over to the session its owner restored the pane as", async () => {
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([pairedProject]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, pairedProject.workspaceId);
    const persisted: PersistedWorkspaceSession = {
      version: 2, timestamp: Date.now(), activeWorkspaceId: pairedProject.workspaceId,
      workspaces: {
        [pairedProject.workspaceId]: {
          activeWorktreePath: pairedProject.repoRoot, workspaceId: pairedProject.workspaceId,
          repoRoot: pairedProject.repoRoot, target: pairedProject.target, remoteWorkspaceId: "remote-project",
          worktrees: [{ path: pairedProject.repoRoot, branch: "main", head: "HEAD", isMain: true, isLocked: false }],
          terminalSessions: {
            "paired-session": {
              localSessionId: "paired-session", backendSessionId: "paired-proxy-123",
              worktreePath: pairedProject.repoRoot, cwd: pairedProject.repoRoot, createdAt: Date.now(),
              daemonEpoch: "epoch-paired", incarnation: "inc-paired",
            },
          },
          layout: {
            splitMode: "none", primaryTabId: "tab-1", secondaryTabId: null, activeTabId: "tab-1",
            tabs: [{ id: "tab-1", label: "paired terminal", sessionId: "paired-session", kind: "terminal" }],
          },
        },
      },
    };
    native.loadSession.mockResolvedValue(persisted);
    const refused = { admitted: false, ownerUnavailable: false, staleTuple: false, blocked: true, affirmativeExit: false, blockedCode: "CONTROL_CONFLICT" };
    const admitted = { admitted: true, ownerUnavailable: false, staleTuple: false, blocked: false, affirmativeExit: false };
    // The former holder is back on the restored session before this window is.
    native.retryPairedSession.mockImplementation(async (request: { backendSessionId: string; takeover?: boolean }) => {
      if (!request.takeover) return refused;
      if (request.backendSessionId === "paired-proxy-456") fixtureEvents.dispatchEvent(new Event("press-carried"));
      return admitted;
    });
    const invoke = vi.spyOn((window as any).__TAURI_INTERNALS__, "invoke").mockImplementation(async (...args: unknown[]) =>
      args[0] === "cmd_terminal_remote_status"
        ? { type: "remoteSessionDetailsOk", details: null, legacyDirectSsh: false, paired: { state: "disconnected", generation: 0,
            failure: { kind: "disconnected", message: "CONTROL_CONFLICT", holder: "Studio", takeover: true, takenGeneration: 0 } } }
        : undefined);
    native.pairedTerminalReattach.mockResolvedValue("paired-proxy-456");
    await renderRestoredApp();
    // The store keys hosts by hostId; the owner is only asked when it is found under that key.
    remoteHostStore.setState((state) => ({ ...state, hosts: { [PAIRED_HOST_ID]: state.hosts["host-a"]! } }));
    notePaneContinuitySupport(PAIRED_HOST_ID, ["paneContinuityV1"]);
    ownerOverride.current = {
      context: { hostId: PAIRED_HOST_ID, generation: "1" },
      capabilities: async () => ({}),
      sessions: async () => ({ sessions: [{
        target: { machineId: "host-a", daemonEpoch: "epoch-next", sessionId: "host-session-2" },
        cwd: pairedProject.repoRoot, running: true,
        continuity: { state: "restored", owned: true, recoveredFrom: "host-session-1" },
      }] }),
      session: async () => ({ status: "expired" }),
    };
    const held = nextFixtureEvent("held");
    const carried = nextFixtureEvent("press-carried");
    try {
      await requestPairedAdmission((result) => { if (result.kind === "blocked") fixtureEvents.dispatchEvent(new Event("held")); });
      await act(async () => { await held.promise; });
      expect(storeObservation.state?.sessions["paired-session"]).toMatchObject({ remoteFailure: { holder: "Studio", takeover: true } });

      // When: the user presses while the owner restarts, so the press names the session it replaced.
      await requestPairedAdmission(() => undefined, true);
      await act(async () => {
        native.terminalRemoteStatusHandler?.({
          sessionId: "paired-proxy-123",
          descriptor: {
            backendSessionId: "paired-proxy-123", hostId: PAIRED_HOST_ID,
            daemonEpoch: "epoch-paired", incarnation: "inc-paired",
            target: { machineId: "host-a", daemonEpoch: "epoch-paired", sessionId: "host-session-1" },
          },
          generation: 0, state: "expired",
          failure: { kind: "expired", message: "SESSION_NOT_FOUND" }, replayGap: null,
        });
        await carried.promise;
      });
    } finally {
      held.dispose();
      carried.dispose();
      invoke.mockRestore();
    }

    // Then: the restored session is asked for first, and the press displaces its holder once.
    expect(native.retryPairedSession.mock.calls.map(([request]) => [request.backendSessionId, request.takeover ?? false])).toEqual([
      ["paired-proxy-123", false], ["paired-proxy-123", true], ["paired-proxy-456", false], ["paired-proxy-456", true],
    ]);
    expect(storeObservation.state?.sessions["paired-session"]).toMatchObject({ backendSessionId: "paired-proxy-456" });
    expect(native.spawnTerminal).not.toHaveBeenCalled();
  });

  it("keeps clean user exit (expired with failure: null) exited without dispatching REMOTE_SESSION_GONE", async () => {
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([pairedProject]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, pairedProject.workspaceId);
    const persisted: PersistedWorkspaceSession = {
      version: 2, timestamp: Date.now(), activeWorkspaceId: pairedProject.workspaceId,
      workspaces: {
        [pairedProject.workspaceId]: {
          activeWorktreePath: pairedProject.repoRoot, workspaceId: pairedProject.workspaceId,
          repoRoot: pairedProject.repoRoot, target: pairedProject.target, remoteWorkspaceId: "remote-project",
          worktrees: [{ path: pairedProject.repoRoot, branch: "main", head: "HEAD", isMain: true, isLocked: false }],
          terminalSessions: {
            "paired-session": {
              localSessionId: "paired-session", backendSessionId: "paired-proxy-123",
              worktreePath: pairedProject.repoRoot, cwd: pairedProject.repoRoot, createdAt: Date.now(),
              daemonEpoch: "epoch-paired", incarnation: "inc-paired",
            },
          },
          layout: {
            splitMode: "none", primaryTabId: "tab-1", secondaryTabId: null, activeTabId: "tab-1",
            tabs: [{ id: "tab-1", label: "paired terminal", sessionId: "paired-session", kind: "terminal" }],
          },
        },
      },
    };
    native.loadSession.mockResolvedValue(persisted);
    native.retryPairedSession.mockResolvedValue({
      admitted: true, ownerUnavailable: false, staleTuple: false, blocked: false, affirmativeExit: false,
      actorIdentity: { backendSessionId: "paired-proxy-123", daemonEpoch: "epoch-paired", incarnation: "inc-paired", generation: 1 },
    });
    await renderRestoredApp();
    const outcomes: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    await requestPairedAdmission((result) => outcomes.push(result));
    await act(async () => {
      native.terminalRemoteStatusHandler?.({
        sessionId: "paired-proxy-123",
        descriptor: {
          backendSessionId: "paired-proxy-123",
          hostId: PAIRED_HOST_ID,
          daemonEpoch: "epoch-paired",
          incarnation: "inc-paired",
          target: { machineId: "host-a", daemonEpoch: "epoch-paired", sessionId: "host-session-1" },
        },
        generation: 0,
        state: "expired",
        failure: null,
        replayGap: null,
      });
    });
    expect(outcomes.at(-1)).toEqual({ kind: "exited" });
    expect(storeObservation.state?.sessions["paired-session"]).toMatchObject({
      backendSessionId: null,
      backendUnavailableReason: null,
      lifecycle: "exited",
      remoteConnectionState: "expired",
    });
  });

  it("asks the daemon before replaying a late connected(38) pendingStatus after CONTROL_CONFLICT and connects at 1 after owner handover", async () => {
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([pairedProject]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, pairedProject.workspaceId);
    const persisted: PersistedWorkspaceSession = {
      version: 2, timestamp: Date.now(), activeWorkspaceId: pairedProject.workspaceId,
      workspaces: {
        [pairedProject.workspaceId]: {
          activeWorktreePath: pairedProject.repoRoot, workspaceId: pairedProject.workspaceId,
          repoRoot: pairedProject.repoRoot, target: pairedProject.target, remoteWorkspaceId: "remote-project",
          worktrees: [{ path: pairedProject.repoRoot, branch: "main", head: "HEAD", isMain: true, isLocked: false }],
          terminalSessions: {
            "paired-session": {
              localSessionId: "paired-session", backendSessionId: "paired-proxy-123",
              worktreePath: pairedProject.repoRoot, cwd: pairedProject.repoRoot, createdAt: Date.now(),
              daemonEpoch: "epoch-paired", incarnation: "inc-paired",
            },
          },
          layout: {
            splitMode: "none", primaryTabId: "tab-1", secondaryTabId: null, activeTabId: "tab-1",
            tabs: [{ id: "tab-1", label: "paired terminal", sessionId: "paired-session", kind: "terminal" }],
          },
        },
      },
    };
    native.loadSession.mockResolvedValue(persisted);
    await renderRestoredApp();
    const identity = { backendSessionId: "paired-proxy-123", daemonEpoch: "epoch-paired", incarnation: "inc-paired" };
    const descriptor = {
      ...identity,
      hostId: PAIRED_HOST_ID,
      target: { machineId: "host-a", daemonEpoch: "epoch-paired", sessionId: "host-session-1" },
    };
    const conflict = { kind: "disconnected" as const, message: "CONTROL_CONFLICT", holder: "Phone", takeover: true };

    // Establish generation 38 on the pane first.
    native.retryPairedSession.mockResolvedValueOnce({
      admitted: true, ownerUnavailable: false, staleTuple: false, blocked: false, affirmativeExit: false,
      actorIdentity: { ...identity, generation: 38 },
    });
    const seedOutcomes: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    const cancelSeed = await requestPairedAdmission((result) => seedOutcomes.push(result));
    await act(async () => {
      native.terminalRemoteStatusHandler?.({
        sessionId: "paired-proxy-123", descriptor, generation: 38, state: "connected", failure: null, replayGap: null,
      });
    });
    cancelSeed();
    expect(storeObservation.state?.sessions["paired-session"]).toMatchObject({
      remoteConnectionState: "connected",
      remoteGeneration: 38,
    });

    // 1. Live race: CONTROL_CONFLICT arrives while a late connected(38) is buffered as pendingStatus.
    let releaseRetry!: (result: import("./lib/types").PairedSessionRetryResult) => void;
    const retryPromise = new Promise<import("./lib/types").PairedSessionRetryResult>((resolve) => { releaseRetry = resolve; });
    native.retryPairedSession.mockReturnValueOnce(retryPromise);
    const invoke = vi.spyOn((window as any).__TAURI_INTERNALS__, "invoke").mockImplementation(async (...args: unknown[]) =>
      args[0] === "cmd_terminal_remote_status"
        ? { type: "remoteSessionDetailsOk", details: null, legacyDirectSsh: false, paired: { state: "disconnected", generation: 0, failure: conflict } }
        : undefined);
    const raceOutcomes: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    const cancelRace = await requestPairedAdmission((result) => raceOutcomes.push(result), true);
    await act(async () => {
      native.terminalRemoteStatusHandler?.({
        sessionId: "paired-proxy-123", descriptor, generation: 0, state: "disconnected", failure: conflict, replayGap: null,
      });
      native.terminalRemoteStatusHandler?.({
        sessionId: "paired-proxy-123", descriptor, generation: 38, state: "connected", failure: null, replayGap: null,
      });
      releaseRetry({
        admitted: true, ownerUnavailable: false, staleTuple: false, blocked: false, affirmativeExit: false,
        actorIdentity: { ...identity, generation: null },
      });
      await retryPromise;
    });
    cancelRace();
    expect(raceOutcomes.at(-1)).toEqual({ kind: "blocked", reason: "CONTROL_CONFLICT" });
    expect(
      invoke.mock.calls.some(
        ([cmd, args]) => cmd === "cmd_terminal_remote_status" && (args as { sessionId?: string })?.sessionId === "paired-proxy-123",
      ),
    ).toBe(true);

    // 2. Owner handover at 38 -> "Use here" gets connected(1) and daemon confirms connected(1).
    invoke.mockImplementation(async (...args: unknown[]) =>
      args[0] === "cmd_terminal_remote_status"
        ? { type: "remoteSessionDetailsOk", details: null, legacyDirectSsh: false, paired: { state: "connected", generation: 1, failure: null } }
        : undefined);
    native.retryPairedSession.mockResolvedValueOnce({
      admitted: true, ownerUnavailable: false, staleTuple: false, blocked: false, affirmativeExit: false,
      actorIdentity: { ...identity, generation: null },
    });
    const handoverOutcomes: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    const cancelHandover = await requestPairedAdmission((result) => handoverOutcomes.push(result), true);
    await act(async () => {
      native.terminalRemoteStatusHandler?.({
        sessionId: "paired-proxy-123", descriptor, generation: 1, state: "connected", failure: null, replayGap: null,
      });
    });
    cancelHandover();
    invoke.mockRestore();
    expect(handoverOutcomes.at(-1)).toMatchObject({
      kind: "ready",
      session: { remoteConnectionState: "connected", remoteGeneration: 1, recoveryState: null },
    });
    expect(storeObservation.state?.sessions["paired-session"]).toMatchObject({
      remoteConnectionState: "connected",
      remoteGeneration: 1,
      recoveryState: null,
    });
  });

  it("always asks the daemon when a refusal was seen during takeover even after reconnecting(0) reset highWater to 0", async () => {
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([pairedProject]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, pairedProject.workspaceId);
    const persisted: PersistedWorkspaceSession = {
      version: 2, timestamp: Date.now(), activeWorkspaceId: pairedProject.workspaceId,
      workspaces: {
        [pairedProject.workspaceId]: {
          activeWorktreePath: pairedProject.repoRoot, workspaceId: pairedProject.workspaceId,
          repoRoot: pairedProject.repoRoot, target: pairedProject.target, remoteWorkspaceId: "remote-project",
          worktrees: [{ path: pairedProject.repoRoot, branch: "main", head: "HEAD", isMain: true, isLocked: false }],
          terminalSessions: {
            "paired-session": {
              localSessionId: "paired-session", backendSessionId: "paired-proxy-123",
              worktreePath: pairedProject.repoRoot, cwd: pairedProject.repoRoot, createdAt: Date.now(),
              daemonEpoch: "epoch-paired", incarnation: "inc-paired",
            },
          },
          layout: {
            splitMode: "none", primaryTabId: "tab-1", secondaryTabId: null, activeTabId: "tab-1",
            tabs: [{ id: "tab-1", label: "paired terminal", sessionId: "paired-session", kind: "terminal" }],
          },
        },
      },
    };
    native.loadSession.mockResolvedValue(persisted);
    await renderRestoredApp();
    const identity = { backendSessionId: "paired-proxy-123", daemonEpoch: "epoch-paired", incarnation: "inc-paired" };
    const descriptor = {
      ...identity,
      hostId: PAIRED_HOST_ID,
      target: { machineId: "host-a", daemonEpoch: "epoch-paired", sessionId: "host-session-1" },
    };
    const conflict = { kind: "disconnected" as const, message: "CONTROL_CONFLICT", holder: "Phone", takeover: true };

    // Reset remoteGeneration to 0 via reconnecting(0) so both captured and current highWater are 0.
    await act(async () => {
      native.terminalRemoteStatusHandler?.({
        sessionId: "paired-proxy-123", descriptor, generation: 0, state: "reconnecting", failure: null, replayGap: null,
      });
    });
    expect(storeObservation.state?.sessions["paired-session"]).toMatchObject({
      remoteConnectionState: "reconnecting",
      remoteGeneration: 0,
    });

    let releaseRetry!: (result: import("./lib/types").PairedSessionRetryResult) => void;
    const retryPromise = new Promise<import("./lib/types").PairedSessionRetryResult>((resolve) => { releaseRetry = resolve; });
    native.retryPairedSession.mockReturnValueOnce(retryPromise);
    const invoke = vi.spyOn((window as any).__TAURI_INTERNALS__, "invoke").mockImplementation(async (...args: unknown[]) =>
      args[0] === "cmd_terminal_remote_status"
        ? { type: "remoteSessionDetailsOk", details: null, legacyDirectSsh: false, paired: { state: "disconnected", generation: 0, failure: conflict } }
        : undefined);

    const outcomes: import("./state/workspaceStore").LocalRecoveryAdmissionResult[] = [];
    const cancel = await requestPairedAdmission((result) => outcomes.push(result), true);
    await act(async () => {
      native.terminalRemoteStatusHandler?.({
        sessionId: "paired-proxy-123", descriptor, generation: 0, state: "disconnected", failure: conflict, replayGap: null,
      });
      native.terminalRemoteStatusHandler?.({
        sessionId: "paired-proxy-123", descriptor, generation: 42, state: "connected", failure: null, replayGap: null,
      });
      releaseRetry({
        admitted: true, ownerUnavailable: false, staleTuple: false, blocked: false, affirmativeExit: false,
        actorIdentity: { ...identity, generation: null },
      });
      await retryPromise;
    });
    cancel();
    const askedDaemon = invoke.mock.calls.some(
      ([cmd, args]) => cmd === "cmd_terminal_remote_status" && (args as { sessionId?: string })?.sessionId === "paired-proxy-123",
    );
    invoke.mockRestore();
    expect(outcomes.at(-1)).toEqual({ kind: "blocked", reason: "CONTROL_CONFLICT" });
    expect(askedDaemon).toBe(true);
  });
});

