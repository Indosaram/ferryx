import { act, cleanup, render } from "@testing-library/react";
import { useLayoutEffect } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type {
  PairedSessionRetryResult,
  PersistedWorkspaceSession,
  RegisteredProject,
  TerminalRemoteStatus,
} from "./lib/types";
import type { LocalRecoveryAdmissionResult, WorkspaceState } from "./state/workspaceStore";

if (!(window as any).__TAURI_INTERNALS__) {
  (window as any).__TAURI_INTERNALS__ = {
    invoke: async () => undefined,
    transformCallback: () => 1,
  };
}

const native = vi.hoisted(() => ({
  registerProject: vi.fn(),
  registerRemoteProject: vi.fn(),
  listWorktrees: vi.fn(),
  describeTerminal: vi.fn(),
  watchDagProject: vi.fn(),
  loadSession: vi.fn(),
  saveSession: vi.fn(),
  isTauriRuntime: vi.fn(),
  retryPairedSession: vi.fn(),
  getTerminalRemoteStatus: vi.fn(),
  terminalRemoteStatusHandler: null as null | ((status: TerminalRemoteStatus) => void),
}));
const storeObservation = vi.hoisted(() => ({ state: null as WorkspaceState | null }));
const fixtureEvents = vi.hoisted(() => new EventTarget());

vi.mock("./state/workspaceStore", async (original) => {
  const actual = await original<typeof import("./state/workspaceStore")>();
  return {
    ...actual,
    useWorkspaceStore: (options: Parameters<typeof actual.useWorkspaceStore>[0]) => {
      const store = actual.useWorkspaceStore(options);
      storeObservation.state = store.state;
      return store;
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
  onTerminalRemoteStatus: async (handler: (status: TerminalRemoteStatus) => void) => {
    native.terminalRemoteStatusHandler = handler;
    return () => {
      if (native.terminalRemoteStatusHandler === handler) native.terminalRemoteStatusHandler = null;
    };
  },
  onTerminalLifecycle: async () => () => undefined,
  onTerminalOutput: async () => () => undefined,
  onPairedHostPanesChanged: async () => () => undefined,
  onPairedSessionNotSent: async () => () => undefined,
  onSessionCorrupted: async () => () => undefined,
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

vi.mock("./lib/unusedSession", async (importOriginal) => ({
  ...await importOriginal<typeof import("./lib/unusedSession")>(),
  readSharedLayout: async () => null,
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

vi.mock("./lib/sshHosts", async (importOriginal) => {
  // One value for every render, as the real hook holds its list in state: a list made per render
  // runs each effect that reads it after every render, and the app then renders without end.
  const none = { hosts: [], loading: false, error: null, refresh: async () => [] };
  return { ...await importOriginal<typeof import("./lib/sshHosts")>(), useSshHosts: () => none };
});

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

let requestRecoveryAdmission: ((
  frontendSessionId: string,
  onResult: (result: LocalRecoveryAdmissionResult) => void,
  targetWorkspaceId?: string,
  takeover?: boolean,
) => () => void) | null = null;
const admissionCancellations = new Set<() => void>();

vi.mock("./components/TerminalSplitView", () => ({
  TerminalSplitView: ({
    onRefreshSessionIdentity,
  }: {
    onRefreshSessionIdentity?: (
      frontendSessionId: string,
      onResult: (result: LocalRecoveryAdmissionResult) => void,
      targetWorkspaceId?: string,
      takeover?: boolean,
    ) => () => void;
  }) => {
    useLayoutEffect(() => {
      requestRecoveryAdmission = onRefreshSessionIdentity
        ? (sessionId, onResult, targetWorkspaceId, takeover) => {
          const cancel = onRefreshSessionIdentity(sessionId, onResult, targetWorkspaceId, takeover);
          admissionCancellations.add(cancel);
          return () => {
            admissionCancellations.delete(cancel);
            cancel();
          };
        }
        : null;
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
import { clearWorkspaceSnapshot } from "./state/workspaceSnapshotCache";
import { clearHmrWorkspaceState } from "./state/hmrWorkspaceState";

const PAIRED_HOST_ID = "https://relay.example.com/host/host-a";

const pairedProject: RegisteredProject = {
  workspaceId: `daemon:${"a".repeat(64)}`,
  repoRoot: "/srv/repo",
  gitRoot: null,
  target: { kind: "pairedDaemon", hostId: PAIRED_HOST_ID },
  remoteWorkspaceId: "remote-project",
};

function nextFixtureEvent(name: string) {
  let dispose = () => {};
  let timer: ReturnType<typeof setTimeout> | undefined;
  let settled = false;
  let rejectWait!: (reason: Error) => void;
  const promise = new Promise<void>((resolve, reject) => {
    rejectWait = reject;
    const listener = () => {
      settled = true;
      dispose();
      resolve();
    };
    dispose = () => {
      clearTimeout(timer);
      fixtureEvents.removeEventListener(name, listener);
    };
    fixtureEvents.addEventListener(name, listener);
  });
  return {
    get promise() {
      if (!settled && timer === undefined) {
        timer = setTimeout(() => {
          dispose();
          rejectWait(new Error(`Missing fixture event: ${name}`));
        }, 1000);
      }
      return promise;
    },
    dispose,
  };
}

async function flushMicrotasks() {
  for (let i = 0; i < 10; i += 1) {
    await Promise.resolve();
  }
}

async function renderRestoredApp() {
  const ready = nextFixtureEvent("restored-split");
  try {
    let view!: ReturnType<typeof render>;
    await act(async () => {
      view = render(<App />);
    });
    await ready.promise;
    return view;
  } finally {
    ready.dispose();
  }
}

/** What the next request is answered with. A value queued on the mock would be taken before the
 * implementation that reports the request, which then is never reported. */
let nextAnswer: unknown;
const answerNextRetry = (answer: unknown) => { nextAnswer = answer; };

async function requestPairedAdmission(
  onResult: (result: LocalRecoveryAdmissionResult) => void,
  takeover?: boolean,
) {
  const entered = nextFixtureEvent("retry-entered");
  const original = native.retryPairedSession.getMockImplementation();
  native.retryPairedSession.mockImplementationOnce((...args: unknown[]) => {
    const result = nextAnswer ?? original?.(...args);
    nextAnswer = undefined;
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

function makePersistedSession(): PersistedWorkspaceSession {
  return {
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
}

describe("App paired doubtful connected verification", () => {
  beforeEach(() => {
    localStorage.clear();
    remoteHostStore.setState(() => ({
      hosts: {
        "host-a": {
          hostId: PAIRED_HOST_ID,
          name: "Host A",
          address: "127.0.0.1",
          transport: "relay",
          authStatus: "paired",
          online: true,
          generation: "1",
          grantScope: "machine",
        },
      },
      activeHostId: null,
      discovering: false,
      nativeStatus: "ready",
      machineFeaturesEnabled: true,
    }));
    resetWorkspaceRestore();
    clearWorkspaceSnapshot();
    clearHmrWorkspaceState();
    vi.clearAllMocks();
    native.retryPairedSession.mockReset();
    native.getTerminalRemoteStatus.mockReset();
    native.loadSession.mockReset();
    native.saveSession.mockReset();
    storeObservation.state = null;
    requestRecoveryAdmission = null;
    native.terminalRemoteStatusHandler = null;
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
    native.describeTerminal.mockResolvedValue(null);
    native.loadSession.mockResolvedValue(null);
    native.saveSession.mockResolvedValue(undefined);
    native.watchDagProject.mockImplementation(async (projectPath: string) => ({ projectPath, runs: [] }));
    native.retryPairedSession.mockResolvedValue({
      admitted: true,
      ownerUnavailable: false,
      staleTuple: false,
      blocked: false,
      affirmativeExit: false,
    });
    native.getTerminalRemoteStatus.mockResolvedValue({
      type: "remoteSessionDetailsOk",
      details: null,
      legacyDirectSsh: false,
    });
  });

  afterEach(() => {
    for (const cancel of admissionCancellations) cancel();
    admissionCancellations.clear();
    cleanup();
    resetWorkspaceRestore();
    remoteHostStore.reset();
    clearWorkspaceSnapshot();
    clearHmrWorkspaceState();
  });

  it("asks the daemon before replaying a late connected(38) pendingStatus after CONTROL_CONFLICT and connects at 1 after owner handover", async () => {
    localStorage.setItem(PROJECTS_STORAGE_KEY, JSON.stringify([pairedProject]));
    localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, pairedProject.workspaceId);
    native.loadSession.mockResolvedValue(makePersistedSession());
    await renderRestoredApp();
    const identity = { backendSessionId: "paired-proxy-123", daemonEpoch: "epoch-paired", incarnation: "inc-paired" };
    const descriptor = {
      ...identity,
      hostId: PAIRED_HOST_ID,
      target: { machineId: "host-a", daemonEpoch: "epoch-paired", sessionId: "host-session-1" },
    };
    const conflict = { kind: "disconnected" as const, message: "CONTROL_CONFLICT", holder: "Phone", takeover: true };

    // Establish generation 38 on the pane first.
    answerNextRetry({
      admitted: true, ownerUnavailable: false, staleTuple: false, blocked: false, affirmativeExit: false,
      actorIdentity: { ...identity, generation: 38 },
    });
    const seedOutcomes: LocalRecoveryAdmissionResult[] = [];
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
    let releaseRetry!: (result: PairedSessionRetryResult) => void;
    const retryPromise = new Promise<PairedSessionRetryResult>((resolve) => { releaseRetry = resolve; });
    answerNextRetry(retryPromise);
    native.getTerminalRemoteStatus.mockClear();
    native.getTerminalRemoteStatus.mockResolvedValueOnce({
      type: "remoteSessionDetailsOk",
      details: null,
      legacyDirectSsh: false,
      paired: { state: "disconnected", generation: 0, failure: conflict },
    });
    const raceOutcomes: LocalRecoveryAdmissionResult[] = [];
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
      await flushMicrotasks();
    });
    cancelRace();
    expect(raceOutcomes.at(-1)).toEqual({ kind: "blocked", reason: "CONTROL_CONFLICT" });
    expect(native.getTerminalRemoteStatus).toHaveBeenCalledWith("paired-proxy-123");

    // 2. Owner handover at 38 -> "Use here" gets connected(1) and daemon confirms connected(1).
    native.getTerminalRemoteStatus.mockClear();
    native.getTerminalRemoteStatus.mockResolvedValueOnce({
      type: "remoteSessionDetailsOk",
      details: null,
      legacyDirectSsh: false,
      paired: { state: "connected", generation: 1, failure: null },
    });
    answerNextRetry({
      admitted: true, ownerUnavailable: false, staleTuple: false, blocked: false, affirmativeExit: false,
      actorIdentity: { ...identity, generation: null },
    });
    const handoverOutcomes: LocalRecoveryAdmissionResult[] = [];
    const cancelHandover = await requestPairedAdmission((result) => handoverOutcomes.push(result), true);
    await act(async () => {
      native.terminalRemoteStatusHandler?.({
        sessionId: "paired-proxy-123", descriptor, generation: 1, state: "connected", failure: null, replayGap: null,
      });
      await flushMicrotasks();
    });
    cancelHandover();
    expect(native.getTerminalRemoteStatus).toHaveBeenCalledWith("paired-proxy-123");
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
    native.loadSession.mockResolvedValue(makePersistedSession());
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

    let releaseRetry!: (result: PairedSessionRetryResult) => void;
    const retryPromise = new Promise<PairedSessionRetryResult>((resolve) => { releaseRetry = resolve; });
    answerNextRetry(retryPromise);
    native.getTerminalRemoteStatus.mockClear();
    native.getTerminalRemoteStatus.mockResolvedValueOnce({
      type: "remoteSessionDetailsOk",
      details: null,
      legacyDirectSsh: false,
      paired: { state: "disconnected", generation: 0, failure: conflict },
    });

    const outcomes: LocalRecoveryAdmissionResult[] = [];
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
      await flushMicrotasks();
    });
    cancel();
    expect(outcomes.at(-1)).toEqual({ kind: "blocked", reason: "CONTROL_CONFLICT" });
    expect(native.getTerminalRemoteStatus).toHaveBeenCalledWith("paired-proxy-123");
  });
});
