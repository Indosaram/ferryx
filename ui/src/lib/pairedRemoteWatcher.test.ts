import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  isRemoteSessionGoneCode,
  isTransientRemoteReconnectError,
  notifyPairedNotSent,
  PAIRED_REMOTE_WATCHER_RETRY_INTERVAL_MS,
  startPairedRemoteWatcher,
  type PairedRemoteWatcherProject,
} from "./pairedRemoteWatcher";
import { isMachineAwaited, noteMachineAsked, resetMachineContactForTests } from "./machineContact";
import type { ReachabilityState } from "./pairedHostReachability";
import type { TerminalRemoteStatus, TerminalSession } from "./types";
import { workspaceReducer, type LocalRecoveryAdmissionResult, type WorkspaceAction, type WorkspaceState } from "../state/workspaceStore";
import { notePaneContinuitySupport, resetPaneContinuitySupport } from "./paneContinuity";
import { pairedPaneRetry, type PairedOwnerAdapter } from "./pairedPaneRebind";

const native = vi.hoisted(() => ({
  pairedTerminalReattach: vi.fn(async (_descriptor: unknown) => "daemon-session:replacement"),
  describeTerminal: vi.fn(async (_sessionId: string) => ({ incarnation: "inc-2" })),
  getTerminalRemoteStatus: vi.fn(),
}));
vi.mock("./tauri", async (importOriginal) => ({ ...await importOriginal<typeof import("./tauri")>(), ...native }));
vi.mock("./effectiveProjects", async (importOriginal) => ({
  ...await importOriginal<typeof import("./effectiveProjects")>(),
  findListedProject: () => ({
    workspaceId: PAIRED_WORKSPACE_ID,
    target: { kind: "pairedDaemon", hostId: HOST_ID },
    remoteWorkspaceId: "remote-project",
  }),
}));

const HOST_ID = "https://relay.example.com/host/machine-a";
const PAIRED_WORKSPACE_ID = `daemon:${"a".repeat(64)}`;

function pairedSession(overrides: Partial<TerminalSession> = {}): TerminalSession {
  return {
    id: "pane-1",
    workspaceId: PAIRED_WORKSPACE_ID,
    cwd: "/srv/repo",
    worktree: null,
    backendSessionId: "paired-proxy-1",
    daemonEpoch: "epoch-1",
    incarnation: "inc-1",
    lifecycle: "running",
    remoteConnectionState: "connected",
    remoteGeneration: 1,
    ...overrides,
  } as TerminalSession;
}

function makeState(sessions: TerminalSession[]): WorkspaceState {
  return {
    workspaceId: PAIRED_WORKSPACE_ID,
    worktrees: [],
    activeWorktreePath: "/srv/repo",
    layout: { activeTabId: null, tabs: [], layoutsByTabId: {} },
    unreadTabIds: {},
    unreadWorktreePaths: {},
    sessions: Object.fromEntries(sessions.map((s) => [s.id, s])),
  } as WorkspaceState;
}

function matchingDescriptor(overrides: Record<string, unknown> = {}) {
  return {
    backendSessionId: "paired-proxy-1",
    hostId: HOST_ID,
    daemonEpoch: "epoch-1",
    incarnation: "inc-1",
    target: { machineId: "machine-a", daemonEpoch: "epoch-1", sessionId: "remote-1" },
    ...overrides,
  };
}

describe("pairedRemoteWatcher", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.useRealTimers();
    resetMachineContactForTests();
  });

  it.each([
    ["attached with a newer link", [["connected", 2]]],
    ["attached again after its link was gone", [["reconnecting", 0], ["connected", 1]]],
  ] as const)("ends the wait for the machine by a pane that is %s, not by the link of the last run", async (_case, reports) => {
    const state = makeState([pairedSession()]);
    const watcher: { emit?: (status: TerminalRemoteStatus) => void } = {};
    const stop = startPairedRemoteWatcher({
      listProjects: () => [{ workspaceId: PAIRED_WORKSPACE_ID, target: { kind: "pairedDaemon", hostId: HOST_ID } }],
      getState: () => state,
      dispatch: () => undefined,
      refreshPaired: () => () => undefined,
      subscribeStatus: async (handler) => {
        watcher.emit = handler;
        return () => undefined;
      },
      subscribeReachability: () => () => undefined,
      getReachability: () => ({ supported: true, entry: null }),
    });
    const report = (reported: TerminalRemoteStatus["state"], generation: number) => watcher.emit!({
      sessionId: "paired-proxy-1", descriptor: matchingDescriptor(), state: reported, generation, failure: null, replayGap: null,
    });
    noteMachineAsked(PAIRED_WORKSPACE_ID);

    report("connected", 1);
    report("connected", 1);
    expect(isMachineAwaited(PAIRED_WORKSPACE_ID)).toBe(true);
    for (const [reported, generation] of reports) report(reported, generation);
    expect(isMachineAwaited(PAIRED_WORKSPACE_ID)).toBe(false);
    stop();
  });

  it("classifies reboot/expiry codes and transient vs permanent reconnect errors", () => {
    expect(isRemoteSessionGoneCode("SESSION_EXPIRED")).toBe(true);
    expect(isRemoteSessionGoneCode("SESSION_NOT_FOUND")).toBe(true);
    expect(isRemoteSessionGoneCode("STALE_EPOCH")).toBe(true);
    expect(isRemoteSessionGoneCode("CONTROL_CONFLICT")).toBe(false);
    expect(isRemoteSessionGoneCode(null)).toBe(false);

    expect(isTransientRemoteReconnectError({ code: "HOST_UNAVAILABLE", message: "down" })).toBe(true);
    expect(isTransientRemoteReconnectError({ code: "TIMEOUT", message: "timed out" })).toBe(true);
    // The hub alone resumes a role conversation: a restored pane must not try again and again.
    expect(isTransientRemoteReconnectError({ code: "LAUNCH_PROFILE_HUB_ONLY", message: "only the hub resumes it" })).toBe(false);
    expect(isTransientRemoteReconnectError({ code: "SPAWN_ATTEMPT_TIMEOUT", message: "Agent reconnect did not finish in time." })).toBe(true);
    expect(isTransientRemoteReconnectError({ code: "PAIRED_PROXY_UNAVAILABLE", message: "proxy down" })).toBe(true);
    expect(isTransientRemoteReconnectError({ code: "OPERATION_OUTCOME_UNKNOWN", message: "ambiguous" })).toBe(true);
    expect(isTransientRemoteReconnectError({ code: "MACHINE_SERVICE_UNAVAILABLE", message: "booting" })).toBe(true);
    expect(isTransientRemoteReconnectError({ code: "IO_ERROR", message: "broken pipe" })).toBe(true);
    expect(isTransientRemoteReconnectError({ code: "IO_ERROR", message: "ssh dropped", details: { stage: "execution", exitCode: 255 } })).toBe(true);
    expect(isTransientRemoteReconnectError({ code: "IO_ERROR", message: "auth refused", details: { stage: "authentication" } })).toBe(false);
    expect(isTransientRemoteReconnectError({ code: "IO_ERROR", message: "command not found", details: { stage: "execution", exitCode: 127 } })).toBe(false);
    expect(isTransientRemoteReconnectError({ code: "SSH_GRANT_FAILED", message: "denied", details: { kind: "authentication" } })).toBe(false);
    expect(isTransientRemoteReconnectError({ code: "STALE_GENERATION", message: "revoked" })).toBe(false);
    expect(isTransientRemoteReconnectError({ code: "PAIRED_HOST_STALE_GENERATION", message: "revoked" })).toBe(false);
    expect(isTransientRemoteReconnectError({ code: "PAIRED_HOST_MIGRATION_PENDING", message: "migrating" })).toBe(false);
    expect(isTransientRemoteReconnectError({ code: "INTERNAL", message: "x", details: { machineError: { retryable: true } } })).toBe(true);
    expect(isTransientRemoteReconnectError({ code: "IO_ERROR", message: "x", details: { machineError: { retryable: false } } })).toBe(false);
    expect(isTransientRemoteReconnectError({ code: "INTERNAL", message: "x", details: { ambiguous: true } })).toBe(true);
    expect(isTransientRemoteReconnectError(new Error("Connection refused while rebooting"))).toBe(true);
    expect(isTransientRemoteReconnectError({ code: "AGENT_RESUME_INVALID", message: "bad ref" })).toBe(false);
    expect(isTransientRemoteReconnectError({ code: "PAIRED_HOST_UNAUTHORIZED", message: "revoked" })).toBe(false);
    expect(isTransientRemoteReconnectError(new Error("Agent executable unavailable"))).toBe(false);
  });

  it("applies live disconnect, reconnect, and reboot-gone events to mounted paired panes", async () => {
    const project: PairedRemoteWatcherProject = {
      workspaceId: PAIRED_WORKSPACE_ID,
      target: { kind: "pairedDaemon", hostId: HOST_ID },
    };
    let state = makeState([pairedSession()]);
    const actions: WorkspaceAction[] = [];
    let emitStatus: ((status: TerminalRemoteStatus) => void) | null = null;

    const stop = startPairedRemoteWatcher({
      listProjects: () => [project],
      getState: (id) => (id === PAIRED_WORKSPACE_ID ? state : null),
      dispatch: (_id, action) => {
        actions.push(action);
        if (action.type === "RESTORE_WORKSPACE") state = action.state;
      },
      refreshPaired: vi.fn(() => () => undefined),
      subscribeStatus: async (handler) => {
        emitStatus = handler;
        return () => { emitStatus = null; };
      },
      subscribeReachability: () => () => undefined,
      getReachability: () => ({ supported: true, entry: null }),
    });

    await Promise.resolve();
    expect(emitStatus).not.toBeNull();

    // 1. Mid-session network outage drops controller (generation 0, reconnecting).
    emitStatus!({
      sessionId: "paired-proxy-1",
      descriptor: matchingDescriptor(),
      state: "reconnecting",
      generation: 0,
      failure: { kind: "disconnected", message: "PAIRED_HOST_UNAVAILABLE" },
      replayGap: null,
    });
    expect(state.sessions["pane-1"].remoteConnectionState).toBe("reconnecting");

    // 2. Network returns and proxy reattaches at generation 2.
    emitStatus!({
      sessionId: "paired-proxy-1",
      descriptor: matchingDescriptor(),
      state: "connected",
      generation: 2,
      failure: null,
      replayGap: null,
    });
    expect(state.sessions["pane-1"].remoteConnectionState).toBe("connected");
    expect(state.sessions["pane-1"].remoteGeneration).toBe(2);
    expect(state.sessions["pane-1"].remoteFailure).toBeNull();

    // 3. Remote host reboots: daemon reports expired/SESSION_NOT_FOUND at generation 0.
    // A project without an owner to ask loses its pane at once.
    emitStatus!({
      sessionId: "paired-proxy-1",
      descriptor: matchingDescriptor(),
      state: "expired",
      generation: 0,
      failure: { kind: "expired", message: "SESSION_NOT_FOUND" },
      replayGap: null,
    });
    expect(actions.at(-1)).toEqual({
      type: "REMOTE_SESSION_GONE",
      sessionId: "pane-1",
      backendSessionId: "paired-proxy-1",
    });

    stop();
    expect(emitStatus).toBeNull();
  });

  it("follows who holds a pane and never retries it by itself", async () => {
    const project: PairedRemoteWatcherProject = {
      workspaceId: PAIRED_WORKSPACE_ID,
      target: { kind: "pairedDaemon", hostId: HOST_ID },
    };
    let state = makeState([pairedSession()]);
    let emitStatus: ((status: TerminalRemoteStatus) => void) | null = null;
    const refreshPaired = vi.fn(() => () => undefined);
    const stop = startPairedRemoteWatcher({
      listProjects: () => [project],
      getState: (id) => (id === PAIRED_WORKSPACE_ID ? state : null),
      dispatch: (_id, action) => { if (action.type === "RESTORE_WORKSPACE") state = action.state; },
      refreshPaired,
      subscribeStatus: async (handler) => {
        emitStatus = handler;
        return () => { emitStatus = null; };
      },
      subscribeReachability: () => () => undefined,
      getReachability: () => ({ supported: true, entry: null }),
    });
    await Promise.resolve();
    for (const holder of ["Studio", "Laptop"]) {
      emitStatus!({
        sessionId: "paired-proxy-1", descriptor: matchingDescriptor(), state: "disconnected", generation: 0,
        failure: { kind: "disconnected", message: "CONTROL_CONFLICT", holder, takeover: true }, replayGap: null,
      });
      expect(state.sessions["pane-1"]).toMatchObject({
        recoveryState: { phase: "blocked", reason: "CONTROL_CONFLICT" },
        remoteFailure: { holder, takeover: true },
      });
    }
    window.dispatchEvent(new Event("online"));
    await vi.advanceTimersByTimeAsync(10 * 60_000);
    expect(refreshPaired).not.toHaveBeenCalled();
    stop();
  });

  it("nudges disconnected paired panes on host online transition, window online, and periodic tick", async () => {
    const project: PairedRemoteWatcherProject = {
      workspaceId: PAIRED_WORKSPACE_ID,
      target: { kind: "pairedDaemon", hostId: HOST_ID },
    };
    let state = makeState([
      pairedSession({ remoteConnectionState: "disconnected", remoteGeneration: 0 }),
    ]);
    let reachabilityState: ReachabilityState = "offline";
    const reachListeners = new Set<() => void>();
    const onHostOnline = vi.fn();
    const attempt: { settle: ((result: LocalRecoveryAdmissionResult) => void) | null } = { settle: null };
    const refreshPaired = vi.fn((_wsId: string, _sessId: string, onResult: (result: LocalRecoveryAdmissionResult) => void) => {
      attempt.settle = onResult;
      onResult({ kind: "pending" });
      return () => undefined;
    });

    const stop = startPairedRemoteWatcher({
      listProjects: () => [project],
      getState: (id) => (id === PAIRED_WORKSPACE_ID ? state : null),
      dispatch: (_id, action) => {
        if (action.type === "RESTORE_WORKSPACE") state = action.state;
      },
      refreshPaired,
      subscribeStatus: async () => () => undefined,
      subscribeReachability: (listener) => {
        reachListeners.add(listener);
        return () => reachListeners.delete(listener);
      },
      getReachability: () => ({
        supported: true,
        entry: {
          hostId: HOST_ID,
          generation: "1",
          state: reachabilityState,
          checkedAtMs: Date.now(),
          lastError: null,
        },
      }),
      onHostOnline,
      retryIntervalMs: 30_000,
    });

    // No eager refresh on mount.
    expect(refreshPaired).not.toHaveBeenCalled();

    // Host comes back online: notifies host-online callback and starts refresh.
    reachabilityState = "online";
    for (const listener of reachListeners) listener();
    expect(onHostOnline).toHaveBeenCalledWith(HOST_ID);
    expect(refreshPaired).toHaveBeenCalledTimes(1);

    // Suppose that attempt times out ("cancelled"); next 30s safety tick retries automatically.
    attempt.settle?.({ kind: "cancelled" });
    await vi.advanceTimersByTimeAsync(30_000);
    expect(refreshPaired).toHaveBeenCalledTimes(2);

    // When the retry resolves ready, the session returns to connected and subsequent ticks stop dialing.
    attempt.settle?.({
      kind: "ready",
      session: { ...state.sessions["pane-1"], remoteConnectionState: "connected", remoteGeneration: 3 },
    });
    expect(state.sessions["pane-1"].remoteConnectionState).toBe("connected");
    expect(state.sessions["pane-1"].remoteGeneration).toBe(3);

    await vi.advanceTimersByTimeAsync(60_000);
    expect(refreshPaired).toHaveBeenCalledTimes(2);

    stop();
  });

  it("keeps clean user exits exited instead of dispatching REMOTE_SESSION_GONE and rejects unfenced frames", async () => {
    const project: PairedRemoteWatcherProject = {
      workspaceId: PAIRED_WORKSPACE_ID,
      target: { kind: "pairedDaemon", hostId: HOST_ID },
    };
    let state = makeState([pairedSession({ remoteGeneration: 3 })]);
    const actions: WorkspaceAction[] = [];
    let emitStatus: ((status: TerminalRemoteStatus) => void) | null = null;

    const stop = startPairedRemoteWatcher({
      listProjects: () => [project],
      getState: (id) => (id === PAIRED_WORKSPACE_ID ? state : null),
      dispatch: (_id, action) => {
        actions.push(action);
        if (action.type === "RESTORE_WORKSPACE") state = action.state;
      },
      refreshPaired: vi.fn(() => () => undefined),
      subscribeStatus: async (handler) => {
        emitStatus = handler;
        return () => { emitStatus = null; };
      },
      subscribeReachability: () => () => undefined,
      getReachability: () => ({ supported: true, entry: null }),
    });

    await Promise.resolve();

    // Unfenced descriptor-less gone frame must be ignored.
    emitStatus!({
      sessionId: "paired-proxy-1",
      state: "expired",
      generation: 0,
      failure: { kind: "expired", message: "SESSION_NOT_FOUND" },
      replayGap: null,
    });
    expect(actions).toHaveLength(0);

    // Controllerless reconnecting does not erase generation high-water mark (3): stale gen 2 connected is ignored.
    emitStatus!({
      sessionId: "paired-proxy-1",
      descriptor: matchingDescriptor(),
      state: "reconnecting",
      generation: 0,
      failure: null,
      replayGap: null,
    });
    emitStatus!({
      sessionId: "paired-proxy-1",
      descriptor: matchingDescriptor(),
      state: "connected",
      generation: 2,
      failure: null,
      replayGap: null,
    });
    expect(state.sessions["pane-1"].remoteConnectionState).toBe("reconnecting");

    // Clean user exit (`state: "expired", failure: null`) dispatches REMOTE_SESSION_EXITED (NO REMOTE_SESSION_GONE).
    emitStatus!({
      sessionId: "paired-proxy-1",
      descriptor: matchingDescriptor(),
      state: "expired",
      generation: 0,
      failure: null,
      replayGap: null,
    });
    expect(actions.some((action) => action.type === "REMOTE_SESSION_GONE")).toBe(false);
    expect(actions.at(-1)).toEqual({
      type: "REMOTE_SESSION_EXITED",
      sessionId: "pane-1",
      backendSessionId: "paired-proxy-1",
    });

    stop();
  });

  it("nudges parked connected paired panes when their host recovers from offline to online", async () => {
    const project: PairedRemoteWatcherProject = {
      workspaceId: PAIRED_WORKSPACE_ID,
      target: { kind: "pairedDaemon", hostId: HOST_ID },
    };
    const state = makeState([pairedSession({ remoteConnectionState: "connected", remoteGeneration: 2 })]);
    let reachabilityState: ReachabilityState = "online";
    const reachListeners = new Set<() => void>();
    const refreshPaired = vi.fn(() => () => undefined);

    const stop = startPairedRemoteWatcher({
      listProjects: () => [project],
      getState: (id) => (id === PAIRED_WORKSPACE_ID ? state : null),
      dispatch: vi.fn(),
      refreshPaired,
      subscribeStatus: async () => () => undefined,
      subscribeReachability: (listener) => {
        reachListeners.add(listener);
        return () => reachListeners.delete(listener);
      },
      getReachability: () => ({
        supported: true,
        entry: {
          hostId: HOST_ID,
          generation: "1",
          state: reachabilityState,
          checkedAtMs: Date.now(),
          lastError: null,
        },
      }),
      retryIntervalMs: 30_000,
    });

    // Periodic tick while host stays online must NOT probe healthy connected panes.
    await vi.advanceTimersByTimeAsync(60_000);
    expect(refreshPaired).not.toHaveBeenCalled();

    // Host goes offline (e.g. reboot) and comes back online: parked connected pane IS probed.
    reachabilityState = "offline";
    for (const listener of reachListeners) listener();
    reachabilityState = "online";
    for (const listener of reachListeners) listener();
    expect(refreshPaired).toHaveBeenCalledTimes(1);

    stop();
  });
});

describe("paired panes whose owner restores them", () => {
  const project: PairedRemoteWatcherProject = {
    workspaceId: PAIRED_WORKSPACE_ID,
    target: { kind: "pairedDaemon", hostId: HOST_ID },
    remoteWorkspaceId: "remote-project",
  };

  beforeEach(() => {
    resetPaneContinuitySupport();
    native.pairedTerminalReattach.mockClear();
  });

  function ownerRow(sessionId: string, overrides: Record<string, unknown> = {}) {
    return {
      target: { machineId: "machine-a", daemonEpoch: "epoch-2", sessionId },
      cwd: "/srv/repo",
      running: true,
      providerSession: null,
      continuity: { state: "restored", owned: true, recoveredFrom: "remote-1" },
      ...overrides,
    };
  }

  /** Starts a watcher on one pane, reports its session gone, and resolves on the named action. */
  async function reportGone(
    session: TerminalSession,
    rows: unknown[],
    awaited: WorkspaceAction["type"],
    capabilities: string[] = ["paneContinuityV1"],
    paneEnded?: "closed" | "exited",
  ) {
    notePaneContinuitySupport(HOST_ID, capabilities);
    let state = { ...makeState([session]), activityBySessionId: {} } as WorkspaceState;
    const actions: WorkspaceAction[] = [];
    let settled: () => void = () => {};
    const done = new Promise<void>((resolve) => { settled = resolve; });
    const owner = {
      context: { hostId: HOST_ID, generation: "1" },
      capabilities: vi.fn(async () => ({})),
      sessions: vi.fn(async () => ({ sessions: rows, completeness: "complete" })),
      // Without `paneEnded` the owner has no record of the pane at all.
      session: vi.fn(async () => {
        throw { code: "SESSION_NOT_FOUND", message: "gone", ...(paneEnded ? { details: { paneEnded } } : {}) };
      }),
    };
    let emit: (status: TerminalRemoteStatus) => void = () => {};
    const stop = startPairedRemoteWatcher({
      listProjects: () => [project],
      getState: () => state,
      dispatch: (_id, action) => {
        state = workspaceReducer(state, action);
        actions.push(action);
        if (action.type === awaited) settled();
      },
      refreshPaired: vi.fn(() => () => undefined),
      ownerFor: () => owner as unknown as PairedOwnerAdapter,
      subscribeStatus: async (handler) => {
        emit = handler;
        return () => undefined;
      },
      subscribeReachability: () => () => undefined,
      getReachability: () => ({ supported: true, entry: null }),
      retryIntervalMs: 0,
    });
    await Promise.resolve();
    emit({
      sessionId: "paired-proxy-1",
      descriptor: matchingDescriptor(),
      state: "expired",
      generation: 1,
      failure: { kind: "expired", message: "SESSION_NOT_FOUND" },
    } as TerminalRemoteStatus);
    await done;
    stop();
    return { session: state.sessions[session.id], actions, owner };
  }

  it.each([
    ["agent", { agentType: "claude", providerSession: { key: "session_id" as const, id: "conv-1" } }],
    ["shell", {}],
  ])("moves a lost %s pane to the session that replaced it", async (_kind, identity) => {
    const result = await reportGone(pairedSession(identity), [ownerRow("remote-2")], "REBIND_SESSION_BACKEND");

    expect(result.session).toMatchObject({
      ...identity,
      id: "pane-1",
      backendSessionId: "daemon-session:replacement",
      ownerSessionId: "remote-2",
      daemonEpoch: "epoch-2",
      incarnation: "inc-2",
      lastOutputSequence: null,
    });
    expect(native.pairedTerminalReattach).toHaveBeenCalledTimes(1);
    expect(result.actions.map((action) => action.type)).not.toContain("REMOTE_SESSION_GONE");
  });

  it("keeps a pane that is still being restored, without marking it lost", async () => {
    const restoring = { state: "restoring", owned: true, recoveredFrom: "remote-1" };
    const result = await reportGone(
      pairedSession(), [ownerRow("remote-2", { running: false, continuity: restoring })], "PANE_CONTINUITY",
    );

    expect(result.session).toMatchObject({
      backendSessionId: "paired-proxy-1",
      continuity: restoring,
      remoteConnectionState: "reconnecting",
    });
    expect(result.actions.map((action) => action.type)).toEqual(["PANE_CONTINUITY"]);
    expect(native.pairedTerminalReattach).not.toHaveBeenCalled();
  });

  /** A first-time client's pane whose owner was still restoring it; no status will ever arrive for it. */
  async function followFromStart(
    row: unknown,
    awaited: WorkspaceAction["type"],
    overrides: Partial<TerminalSession> = {},
    /** What makes the watcher look: the window coming online, or the host announcing a change. */
    trigger: "online" | "panes" = "online",
  ) {
    const session: TerminalSession = {
      ...pairedSession(),
      backendSessionId: "remote-2",
      ownerSessionId: "remote-2",
      continuity: { state: "restoring", owned: true, recoveredFrom: "remote-1" },
      lifecycle: "starting",
      remoteConnectionState: "disconnected",
      ...overrides,
    };
    let state = { ...makeState([session]), activityBySessionId: {} } as WorkspaceState;
    let panesChanged: (hostId: string) => void = () => {};
    let settled: () => void = () => {};
    const done = new Promise<void>((resolve) => { settled = resolve; });
    const owner = {
      context: { hostId: HOST_ID, generation: "1" },
      capabilities: vi.fn(async () => ({})),
      sessions: vi.fn(async () => ({ sessions: [row] })),
      session: vi.fn(async () => ({ status: "expired" })),
    };
    const stop = startPairedRemoteWatcher({
      listProjects: () => [project],
      getState: () => state,
      dispatch: (_id, action) => {
        state = workspaceReducer(state, action);
        if (action.type === awaited) settled();
      },
      refreshPaired: vi.fn(() => () => undefined),
      ownerFor: () => owner as unknown as PairedOwnerAdapter,
      subscribeStatus: async () => () => undefined,
      subscribeReachability: () => () => undefined,
      getReachability: () => ({ supported: true, entry: null }),
      subscribePanesChanged: async (listener) => {
        panesChanged = listener;
        return () => undefined;
      },
      retryIntervalMs: 0,
    });
    await Promise.resolve();
    if (trigger === "panes") panesChanged(HOST_ID);
    else window.dispatchEvent(new Event("online"));
    await done;
    stop();
    return state.sessions[session.id];
  }

  it("attaches a pane that was restoring when this client first saw it, once it starts", async () => {
    const session = await followFromStart(
      ownerRow("remote-2", { continuity: { state: "restored", owned: true } }), "REBIND_SESSION_BACKEND",
    );

    expect(session).toMatchObject({
      backendSessionId: "daemon-session:replacement",
      ownerSessionId: "remote-2",
      continuity: { state: "restored", owned: true },
    });
  });

  it("ends a pane that was restoring when this client first saw it, once the owner gives up", async () => {
    const failed = { state: "failed", owned: true, reason: "spawn_failed" };
    const session = await followFromStart(
      ownerRow("remote-2", { running: false, continuity: failed }), "PANE_CONTINUITY",
    );

    expect(session).toMatchObject({ backendSessionId: "remote-2", continuity: failed, lifecycle: "exited" });
    expect(native.pairedTerminalReattach).not.toHaveBeenCalled();
  });

  it("attaches a restored pane as soon as its host announces the change", async () => {
    const session = await followFromStart(
      ownerRow("remote-2", { continuity: { state: "restored", owned: true } }), "REBIND_SESSION_BACKEND", {}, "panes",
    );

    expect(session).toMatchObject({ backendSessionId: "daemon-session:replacement", lifecycle: "running" });
  });

  it("reattaches an ended pane once the owner runs it again, whoever pressed Retry", async () => {
    const session = await followFromStart(
      ownerRow("remote-2", { continuity: { state: "restored", owned: true } }), "REBIND_SESSION_BACKEND",
      { continuity: { state: "failed", owned: true, reason: "spawn_failed" }, lifecycle: "exited" }, "panes",
    );

    expect(session).toMatchObject({
      backendSessionId: "daemon-session:replacement", lifecycle: "running",
      continuity: { state: "restored", owned: true },
    });
  });

  it("sends one Retry to the owner for two presses, and offers none without the capability", async () => {
    const pane = pairedSession({ ownerSessionId: "remote-2", lifecycle: "exited" });
    const owner = { capabilities: vi.fn(async () => ({})), restorePane: vi.fn(async () => null) };
    const ownerFor = () => owner as unknown as PairedOwnerAdapter & { restorePane: () => Promise<null> };

    expect(pairedPaneRetry(pane, ownerFor)).toBeNull();
    notePaneContinuitySupport(HOST_ID, ["paneContinuityV1"]);
    const retry = pairedPaneRetry(pane, ownerFor)!;
    await Promise.all([retry(), retry()]);

    expect(owner.restorePane).toHaveBeenCalledTimes(1);
    expect(owner.restorePane).toHaveBeenCalledWith("remote-2");
  });

  it("shows a pane as lost only after two answers without it", async () => {
    const result = await reportGone(pairedSession(), [], "REMOTE_SESSION_GONE");

    // No record proves nothing, so one stale list cannot lose the pane; lost, it stays resumable.
    expect(result.owner.sessions).toHaveBeenCalledTimes(2);
    expect(result.session).toMatchObject({ lifecycle: "exited", continuity: null,
      backendUnavailableReason: "remote_session_gone" });
  });

  it.each(["closed", "exited"] as const)("ends an agent pane its owner recorded as %s on the first answer", async (end) => {
    const agent = { agentType: "claude", providerSession: { key: "session_id" as const, id: "conv-1" } };
    const result = await reportGone(pairedSession(agent), [], "REMOTE_SESSION_GONE", ["paneContinuityV1"], end);

    // The record is the proof, so no second list is asked for, and the pane is never resumed.
    expect(result.owner.sessions).toHaveBeenCalledTimes(1);
    expect(result.session).toMatchObject({ lifecycle: "exited", backendUnavailableReason: null,
      continuity: { state: "none", owned: true, reason: "endedByOwner" } });
  });

  describe("shown on two desktops, one of which controls it", () => {
    beforeEach(() => { vi.useFakeTimers(); });
    afterEach(() => { vi.useRealTimers(); });

    function sharedOwner(ownerSession: () => Promise<unknown> = async () => { throw { code: "SESSION_NOT_FOUND", message: "gone" }; }) {
      const shared = { rows: [ownerRow("remote-1", { continuity: { state: "none", owned: true } })] as unknown[] };
      const owner = {
        context: { hostId: HOST_ID, generation: "1" },
        capabilities: vi.fn(async () => ({})),
        sessions: vi.fn(async (_workspaceId?: string) => ({ sessions: shared.rows, completeness: "complete" })),
        session: vi.fn(ownerSession),
      };
      return { shared, owner };
    }

    async function desktop(owner: ReturnType<typeof sharedOwner>["owner"], panes = [pairedSession()]) {
      let state = { ...makeState(panes), activityBySessionId: {} } as WorkspaceState;
      let emit: (status: TerminalRemoteStatus) => void = () => {};
      let panesChanged: (hostId: string) => void = () => {};
      let saved: () => void = () => {};
      const refreshPaired = vi.fn(() => () => undefined);
      const stop = startPairedRemoteWatcher({
        listProjects: () => [project],
        getState: () => state,
        dispatch: (_id, action) => { state = workspaceReducer(state, action); saved(); },
        subscribeSnapshots: (listener) => { saved = listener; return () => undefined; },
        refreshPaired,
        ownerFor: () => owner as unknown as PairedOwnerAdapter,
        subscribeStatus: async (handler) => { emit = handler; return () => undefined; },
        subscribeReachability: () => () => undefined,
        getReachability: () => ({ supported: true, entry: null }),
        subscribePanesChanged: async (listener) => { panesChanged = listener; return () => undefined; },
      });
      await vi.advanceTimersByTimeAsync(0);
      return {
        stop, refreshPaired, pane: (id = "pane-1") => state.sessions[id]!,
        add: (session: TerminalSession) => { state = { ...state, sessions: { ...state.sessions, [session.id]: session } }; saved(); },
        status: (status: Partial<TerminalRemoteStatus>, backendSessionId = "paired-proxy-1") => emit({
          sessionId: backendSessionId, descriptor: matchingDescriptor({ backendSessionId }), generation: 0, replayGap: null, ...status,
        } as TerminalRemoteStatus),
        panesChanged: () => panesChanged(HOST_ID),
      };
    }

    const heldBy = (holder: string) => ({
      state: "disconnected" as const,
      failure: { kind: "disconnected" as const, message: "CONTROL_CONFLICT", holder, takeover: true },
    });

    async function twoDesktops(owner: ReturnType<typeof sharedOwner>["owner"]) {
      const a = await desktop(owner);
      const b = await desktop(owner);
      a.status({ state: "connected", generation: 1 });
      b.status(heldBy("Studio"));
      expect(b.pane()).toMatchObject({ recoveryState: { phase: "blocked", reason: "CONTROL_CONFLICT" }, ownerSessionId: "remote-1" });
      return { a, b };
    }

    it.each([
      ["before this window listened", true],
      ["before the pane had its proxy", false],
    ])("says who controls a pane whose refusal was announced %s", async (_when, isShown) => {
      const { owner } = sharedOwner();
      native.getTerminalRemoteStatus.mockResolvedValue({ type: "remoteSessionDetailsOk", paired: { generation: 0, ...heldBy("Phone") } });
      const adopted = pairedSession({ backendSessionId: "daemon-session:proxy-1", lifecycle: "working", remoteGeneration: undefined });
      const window = await desktop(owner, isShown ? [adopted] : []);
      if (!isShown) window.add(adopted);

      await vi.advanceTimersByTimeAsync(0);

      expect(window.pane()).toMatchObject({ recoveryState: { phase: "blocked", reason: "CONTROL_CONFLICT" }, remoteFailure: { holder: "Phone" } });
      expect(native.getTerminalRemoteStatus).toHaveBeenCalledTimes(1);

      // An older copy of the panes written back does not hide it for good.
      window.add(adopted);
      await vi.advanceTimersByTimeAsync(0);
      expect(window.pane()).toMatchObject({ remoteFailure: { holder: "Phone" } });
      native.getTerminalRemoteStatus.mockReset();
      window.stop();
    });

    it("asks once about a pane whose proxy tells nothing, until the next check", async () => {
      const { owner } = sharedOwner();
      native.getTerminalRemoteStatus.mockResolvedValue({ type: "remoteSessionDetailsOk", paired: { state: "connected", generation: 1, failure: null } });
      const adopted = pairedSession({ backendSessionId: "daemon-session:proxy-1", lifecycle: "working", remoteGeneration: undefined });
      const window = await desktop(owner, [adopted]);
      for (let change = 0; change < 3; change += 1) {
        window.add(adopted);
        await vi.advanceTimersByTimeAsync(0);
      }
      expect(native.getTerminalRemoteStatus).toHaveBeenCalledTimes(1);

      await vi.advanceTimersByTimeAsync(PAIRED_REMOTE_WATCHER_RETRY_INTERVAL_MS);
      expect(native.getTerminalRemoteStatus).toHaveBeenCalledTimes(2);
      native.getTerminalRemoteStatus.mockReset();
      window.stop();
    });

    it.each(["announced", "checked"] as const)("shows on both that its program ended, once the end is %s", async (how) => {
      const { shared, owner } = sharedOwner(async () => {
        throw { code: "SESSION_NOT_FOUND", message: "gone", details: { paneEnded: "exited" } };
      });
      const { a, b } = await twoDesktops(owner);

      shared.rows = [];
      a.status({ state: "expired", failure: null });
      if (how === "announced") {
        b.panesChanged();
        await vi.advanceTimersByTimeAsync(0);
      } else {
        await vi.advanceTimersByTimeAsync(PAIRED_REMOTE_WATCHER_RETRY_INTERVAL_MS);
      }

      expect(a.pane().lifecycle).toBe("exited");
      expect(b.pane()).toMatchObject({ lifecycle: "exited", recoveryState: null, backendUnavailableReason: null,
        continuity: { state: "none", owned: true, reason: "endedByOwner" } });
      expect(native.pairedTerminalReattach).not.toHaveBeenCalled();
      expect(b.refreshPaired).not.toHaveBeenCalled();
      a.stop();
      b.stop();
    });

    it.each(["announced", "checked", "reported"] as const)("closes the tab of a shell that ended normally on both, once the end is %s", async (how) => {
      const { shared, owner } = sharedOwner(async () => ({ status: "exited", session: ownerRow("remote-1", { running: false }), exit: { code: 0, signal: null } }));
      const { a, b } = await twoDesktops(owner);

      shared.rows = [];
      a.status({ state: "expired", failure: null });
      // One process is one desktop and shares its question about a pane; here both run in one, so
      // the first has its answer before the second asks.
      await vi.advanceTimersByTimeAsync(0);
      if (how === "announced") b.panesChanged();
      if (how === "reported") b.status({ state: "expired", failure: null });
      await vi.advanceTimersByTimeAsync(how === "checked" ? PAIRED_REMOTE_WATCHER_RETRY_INTERVAL_MS : 0);

      for (const window of [a, b]) expect(window.pane()).toBeUndefined();
      a.stop();
      b.stop();
    });

    it("shows the owner's reason on the desktop that was kept out", async () => {
      const { shared, owner } = sharedOwner();
      const { a, b } = await twoDesktops(owner);
      const continuity = { state: "failed", owned: true, reason: "cwdMissing" };

      shared.rows = [ownerRow("remote-1", { running: false, continuity })];
      b.panesChanged();
      await vi.advanceTimersByTimeAsync(0);

      expect(b.pane()).toMatchObject({ lifecycle: "exited", recoveryState: null, remoteFailure: null,
        backendUnavailableReason: null, continuity });
      expect(native.pairedTerminalReattach).not.toHaveBeenCalled();
      a.stop();
      b.stop();
    });

    it("follows the replacement on the desktop that was kept out", async () => {
      const { shared, owner } = sharedOwner();
      const { a, b } = await twoDesktops(owner);

      shared.rows = [ownerRow("remote-2")];
      b.panesChanged();
      await vi.advanceTimersByTimeAsync(0);

      expect(b.pane()).toMatchObject({ backendSessionId: "daemon-session:replacement", ownerSessionId: "remote-2", recoveryState: null });
      expect(native.pairedTerminalReattach).toHaveBeenCalledTimes(1);
      expect(b.refreshPaired).not.toHaveBeenCalled();
      a.stop();
      b.stop();
    });

    it("reads the owner once for many held panes, and leaves the running ones to the user", async () => {
      const { shared, owner } = sharedOwner();
      const ids = Array.from({ length: 20 }, (_, index) => `pane-${index}`);
      const b = await desktop(owner, ids.map((id) => pairedSession({ id, backendSessionId: `proxy-${id}`, ownerSessionId: id })));
      for (const id of ids) {
        b.status({ ...heldBy("Studio"), descriptor: matchingDescriptor({
          backendSessionId: `proxy-${id}`, target: { machineId: "machine-a", daemonEpoch: "epoch-1", sessionId: id },
        }) as TerminalRemoteStatus["descriptor"] }, `proxy-${id}`);
      }
      shared.rows = ids.map((id) => ownerRow(id, { continuity: { state: "none", owned: true } }));

      b.panesChanged();
      await vi.advanceTimersByTimeAsync(0);
      expect(owner.sessions).toHaveBeenCalledTimes(1);
      await vi.advanceTimersByTimeAsync(PAIRED_REMOTE_WATCHER_RETRY_INTERVAL_MS);

      expect(owner.sessions).toHaveBeenCalledTimes(2);
      expect(owner.session).not.toHaveBeenCalled();
      for (const id of ids) {
        expect(b.pane(id)).toMatchObject({ recoveryState: { phase: "blocked" }, remoteFailure: { holder: "Studio" } });
      }
      expect(native.pairedTerminalReattach).not.toHaveBeenCalled();
      expect(b.refreshPaired).not.toHaveBeenCalled();
      b.stop();
    });

    it("reads one list of the owner for all of its ended, waiting and held panes", async () => {
      const { shared, owner } = sharedOwner();
      const panes = (kind: string, overrides: Partial<TerminalSession>) => Array.from({ length: 5 }, (_, index) =>
        pairedSession({ id: `${kind}-${index}`, backendSessionId: `proxy-${kind}-${index}`, ownerSessionId: `${kind}-${index}`, ...overrides }));
      const waiting = panes("waiting", { lifecycle: "starting", remoteConnectionState: "reconnecting",
        continuity: { state: "restoring", owned: true } });
      const ended = panes("ended", { lifecycle: "exited", remoteConnectionState: "disconnected",
        continuity: { state: "none", owned: true, reason: "endedByOwner" } });
      const held = panes("held", { remoteConnectionState: "disconnected",
        recoveryState: { phase: "blocked", reason: "CONTROL_CONFLICT" } });
      const b = await desktop(owner, [...waiting, ...ended, ...held]);
      shared.rows = [
        ...waiting.map(({ id }) => ownerRow(id, { running: false, continuity: { state: "restoring", owned: true } })),
        ...held.map(({ id }) => ownerRow(id, { continuity: { state: "none", owned: true } })),
      ];

      b.panesChanged();
      await vi.advanceTimersByTimeAsync(0);

      expect(owner.sessions).toHaveBeenCalledTimes(1);
      expect(owner.session).not.toHaveBeenCalled();
      expect(b.pane("ended-0").lifecycle).toBe("exited");
      expect(b.pane("held-0").recoveryState).toMatchObject({ reason: "CONTROL_CONFLICT" });
      b.stop();
    });
  });

  describe("doubtful connected verification against daemon status", () => {
    const project: PairedRemoteWatcherProject = {
      workspaceId: PAIRED_WORKSPACE_ID,
      target: { kind: "pairedDaemon", hostId: HOST_ID },
    };
    const conflictFailure = {
      kind: "disconnected" as const,
      message: "CONTROL_CONFLICT",
      holder: "Phone",
      takeover: true,
    };

    const startTestWatcher = async (
      initial: TerminalSession,
      refreshPaired: (
        workspaceId: string,
        sessionId: string,
        onResult: (result: LocalRecoveryAdmissionResult) => void,
      ) => () => void = () => () => undefined,
    ) => {
      let state = makeState([initial]);
      let emit!: (status: TerminalRemoteStatus) => void;
      let notifySaved: () => void = () => {};
      const stop = startPairedRemoteWatcher({
        listProjects: () => [project],
        getState: (id) => (id === PAIRED_WORKSPACE_ID ? state : null),
        dispatch: (_id, action) => {
          state = workspaceReducer(state, action);
          notifySaved();
        },
        subscribeSnapshots: (listener) => {
          notifySaved = listener;
          return () => undefined;
        },
        refreshPaired,
        subscribeStatus: async (handler) => {
          emit = handler;
          return () => undefined;
        },
        subscribeReachability: () => () => undefined,
        getReachability: () => ({ supported: true, entry: null }),
      });
      await vi.advanceTimersByTimeAsync(0);
      return {
        stop,
        pane: () => state.sessions[initial.id]!,
        restore: (snapshot: TerminalSession) => {
          state = workspaceReducer(state, {
            type: "RESTORE_WORKSPACE",
            state: { ...state, sessions: { ...state.sessions, [initial.id]: snapshot } },
          });
          notifySaved();
        },
        push: (status: Partial<TerminalRemoteStatus>) =>
          emit({
            sessionId: "paired-proxy-1",
            descriptor: matchingDescriptor(),
            generation: 0,
            failure: null,
            replayGap: null,
            ...status,
          } as TerminalRemoteStatus),
      };
    };

    beforeEach(() => {
      vi.useFakeTimers();
    });

    afterEach(() => {
      vi.useRealTimers();
      native.getTerminalRemoteStatus.mockReset();
    });

    it("(a) connects at generation 1 after owner handover from 38 when daemon confirms connected(1)", async () => {
      native.getTerminalRemoteStatus.mockResolvedValue({
        type: "remoteSessionDetailsOk",
        details: null,
        legacyDirectSsh: false,
        paired: { state: "connected", generation: 1, failure: null },
      });
      const w = await startTestWatcher(pairedSession({ remoteConnectionState: "connected", remoteGeneration: 38 }));

      w.push({ state: "reconnecting", generation: 0 });
      expect(w.pane().remoteConnectionState).toBe("reconnecting");

      w.push({ state: "connected", generation: 1 });
      await vi.advanceTimersByTimeAsync(0);

      expect(native.getTerminalRemoteStatus).toHaveBeenCalledTimes(1);
      expect(w.pane()).toMatchObject({
        remoteConnectionState: "connected",
        remoteGeneration: 1,
        recoveryState: null,
      });

      // High-water moved down to 1, so generation 2 connects directly without re-asking.
      w.push({ state: "connected", generation: 2 });
      expect(native.getTerminalRemoteStatus).toHaveBeenCalledTimes(1);
      expect(w.pane().remoteGeneration).toBe(2);
      w.stop();
    });

    it("(b) connects at generation 1 after CONTROL_CONFLICT and Use here, and drops a stale refusal when Use here connects at 42", async () => {
      native.getTerminalRemoteStatus.mockResolvedValueOnce({
        type: "remoteSessionDetailsOk",
        details: null,
        legacyDirectSsh: false,
        paired: { state: "connected", generation: 1, failure: null },
      });
      const w = await startTestWatcher(pairedSession({ remoteConnectionState: "connected", remoteGeneration: 38 }));

      w.push({ state: "disconnected", generation: 0, failure: conflictFailure });
      expect(w.pane().recoveryState).toEqual({ phase: "blocked", reason: "CONTROL_CONFLICT" });

      w.push({ state: "connected", generation: 1 });
      await vi.advanceTimersByTimeAsync(0);
      expect(w.pane()).toMatchObject({
        remoteConnectionState: "connected",
        remoteGeneration: 1,
        recoveryState: null,
      });

      // Now connected at 38, PAIRED_NOT_SENT asks the daemon; before that old CONTROL_CONFLICT
      // answer returns, "Use here" connects at 42. The stale answer must not overwrite 42.
      w.push({ state: "connected", generation: 38 });
      let resolveOldRead!: (value: unknown) => void;
      native.getTerminalRemoteStatus
        .mockImplementationOnce(() => new Promise((resolve) => { resolveOldRead = resolve; }))
        .mockResolvedValueOnce({
          type: "remoteSessionDetailsOk",
          details: null,
          legacyDirectSsh: false,
          paired: { state: "connected", generation: 42, failure: null },
        });
      notifyPairedNotSent("paired-proxy-1");
      w.push({ state: "connected", generation: 42 });
      expect(w.pane()).toMatchObject({ remoteConnectionState: "connected", remoteGeneration: 42, recoveryState: null });

      resolveOldRead({
        type: "remoteSessionDetailsOk",
        details: null,
        legacyDirectSsh: false,
        paired: { state: "disconnected", generation: 0, failure: conflictFailure },
      });
      await vi.advanceTimersByTimeAsync(0);

      expect(w.pane()).toMatchObject({
        remoteConnectionState: "connected",
        remoteGeneration: 42,
        recoveryState: null,
      });
      w.stop();
    });

    it("(c) keeps the take-over card on late connected(38) push, refreshPaired ready, and stale RESTORE_WORKSPACE", async () => {
      native.getTerminalRemoteStatus.mockResolvedValue({
        type: "remoteSessionDetailsOk",
        details: null,
        legacyDirectSsh: false,
        paired: { state: "disconnected", generation: 0, failure: conflictFailure },
      });
      let readyCallback: ((result: LocalRecoveryAdmissionResult) => void) | null = null;
      const staleConnected = pairedSession({ remoteConnectionState: "connected", remoteGeneration: 38, recoveryState: null });
      const w = await startTestWatcher(staleConnected, (_ws, _sid, onResult) => {
        readyCallback = onResult;
        return () => undefined;
      });

      // Start a refreshPaired in flight while reconnecting, then receive CONTROL_CONFLICT.
      w.push({ state: "reconnecting", generation: 0 });
      await vi.advanceTimersByTimeAsync(PAIRED_REMOTE_WATCHER_RETRY_INTERVAL_MS);
      expect(readyCallback).not.toBeNull();

      w.push({ state: "disconnected", generation: 0, failure: conflictFailure });
      expect(w.pane().recoveryState).toEqual({ phase: "blocked", reason: "CONTROL_CONFLICT" });

      // 1. Late connected(38) push: daemon says CONTROL_CONFLICT -> card stays.
      w.push({ state: "connected", generation: 38 });
      await vi.advanceTimersByTimeAsync(0);
      expect(w.pane()).toMatchObject({
        remoteConnectionState: "disconnected",
        recoveryState: { phase: "blocked", reason: "CONTROL_CONFLICT" },
      });

      // 2. Late refreshPaired "ready" with connected(38): asks daemon -> card stays.
      readyCallback!({ kind: "ready", session: staleConnected });
      await vi.advanceTimersByTimeAsync(0);
      expect(w.pane()).toMatchObject({
        remoteConnectionState: "disconnected",
        recoveryState: { phase: "blocked", reason: "CONTROL_CONFLICT" },
      });

      // 3. Stale RESTORE_WORKSPACE snapshot with connected(38): asks daemon -> card restored.
      w.restore(staleConnected);
      await vi.advanceTimersByTimeAsync(0);
      expect(w.pane()).toMatchObject({
        remoteConnectionState: "disconnected",
        recoveryState: { phase: "blocked", reason: "CONTROL_CONFLICT" },
      });
      w.stop();
    });

    it("(d) re-asks boundedly when a push arrives while a status read is in flight so the push wins", async () => {
      let resolveFirst!: (value: unknown) => void;
      native.getTerminalRemoteStatus
        .mockImplementationOnce(() => new Promise((resolve) => { resolveFirst = resolve; }))
        .mockResolvedValueOnce({
          type: "remoteSessionDetailsOk",
          details: null,
          legacyDirectSsh: false,
          paired: { state: "disconnected", generation: 0, failure: conflictFailure },
        });
      const w = await startTestWatcher(pairedSession({ remoteConnectionState: "connected", remoteGeneration: 38 }));

      w.push({ state: "disconnected", generation: 0, failure: conflictFailure });
      w.push({ state: "connected", generation: 38 });
      expect(native.getTerminalRemoteStatus).toHaveBeenCalledTimes(1);

      // A newer refusal push arrives before the first read settles with a stale connected(38).
      w.push({ state: "disconnected", generation: 0, failure: conflictFailure });
      resolveFirst({
        type: "remoteSessionDetailsOk",
        details: null,
        legacyDirectSsh: false,
        paired: { state: "connected", generation: 38, failure: null },
      });
      await vi.advanceTimersByTimeAsync(0);

      expect(native.getTerminalRemoteStatus).toHaveBeenCalledTimes(2);
      expect(w.pane()).toMatchObject({
        remoteConnectionState: "disconnected",
        recoveryState: { phase: "blocked", reason: "CONTROL_CONFLICT" },
      });
      w.stop();
    });

    it("(e) retries a failed status read on the 30 s timer so the pane does not stay dead", async () => {
      native.getTerminalRemoteStatus
        .mockRejectedValueOnce(new Error("daemon busy"))
        .mockResolvedValueOnce({
          type: "remoteSessionDetailsOk",
          details: null,
          legacyDirectSsh: false,
          paired: { state: "connected", generation: 1, failure: null },
        });
      const w = await startTestWatcher(pairedSession({ remoteConnectionState: "connected", remoteGeneration: 38 }));

      w.push({ state: "disconnected", generation: 0, failure: conflictFailure });
      w.push({ state: "connected", generation: 1 });
      await vi.advanceTimersByTimeAsync(0);
      expect(native.getTerminalRemoteStatus).toHaveBeenCalledTimes(1);
      expect(w.pane().recoveryState).toEqual({ phase: "blocked", reason: "CONTROL_CONFLICT" });

      await vi.advanceTimersByTimeAsync(PAIRED_REMOTE_WATCHER_RETRY_INTERVAL_MS);
      expect(native.getTerminalRemoteStatus).toHaveBeenCalledTimes(2);
      expect(w.pane()).toMatchObject({
        remoteConnectionState: "connected",
        remoteGeneration: 1,
        recoveryState: null,
      });
      w.stop();
    });

    it("marks the pane for the next 30 s retry after three overtaken verify answers", async () => {
      const resolvers: Array<(value: unknown) => void> = [];
      native.getTerminalRemoteStatus
        .mockImplementationOnce(() => new Promise((resolve) => { resolvers.push(resolve); }))
        .mockImplementationOnce(() => new Promise((resolve) => { resolvers.push(resolve); }))
        .mockImplementationOnce(() => new Promise((resolve) => { resolvers.push(resolve); }))
        .mockResolvedValueOnce({
          type: "remoteSessionDetailsOk",
          details: null,
          legacyDirectSsh: false,
          paired: { state: "connected", generation: 1, failure: null },
        });
      const w = await startTestWatcher(pairedSession({ remoteConnectionState: "connected", remoteGeneration: 38 }));

      w.push({ state: "disconnected", generation: 0, failure: conflictFailure });
      w.push({ state: "connected", generation: 1 });
      expect(native.getTerminalRemoteStatus).toHaveBeenCalledTimes(1);

      // Three answers are overtaken by pushes while each read is in flight; the third
      // swallows a connected(1) push and exhausts the inline retry cap.
      w.push({ state: "disconnected", generation: 0, failure: conflictFailure });
      resolvers[0]!({
        type: "remoteSessionDetailsOk",
        details: null,
        legacyDirectSsh: false,
        paired: { state: "disconnected", generation: 0, failure: conflictFailure },
      });
      await vi.advanceTimersByTimeAsync(0);
      expect(native.getTerminalRemoteStatus).toHaveBeenCalledTimes(2);

      w.push({ state: "disconnected", generation: 0, failure: conflictFailure });
      resolvers[1]!({
        type: "remoteSessionDetailsOk",
        details: null,
        legacyDirectSsh: false,
        paired: { state: "disconnected", generation: 0, failure: conflictFailure },
      });
      await vi.advanceTimersByTimeAsync(0);
      expect(native.getTerminalRemoteStatus).toHaveBeenCalledTimes(3);

      w.push({ state: "connected", generation: 1 });
      resolvers[2]!({
        type: "remoteSessionDetailsOk",
        details: null,
        legacyDirectSsh: false,
        paired: { state: "disconnected", generation: 0, failure: conflictFailure },
      });
      await vi.advanceTimersByTimeAsync(0);
      expect(native.getTerminalRemoteStatus).toHaveBeenCalledTimes(3);
      expect(w.pane().recoveryState).toEqual({ phase: "blocked", reason: "CONTROL_CONFLICT" });

      // The next 30 s tick retries the marked pane and heals it.
      await vi.advanceTimersByTimeAsync(PAIRED_REMOTE_WATCHER_RETRY_INTERVAL_MS);
      expect(native.getTerminalRemoteStatus).toHaveBeenCalledTimes(4);
      expect(w.pane()).toMatchObject({
        remoteConnectionState: "connected",
        remoteGeneration: 1,
        recoveryState: null,
      });
      w.stop();
    });

    it("reads at most once per pane across store changes for a legacy daemon or failing reads until 30 s or a new push", async () => {
      const staleConnected = pairedSession({ remoteConnectionState: "connected", remoteGeneration: 38, recoveryState: null });

      // 1. Older local daemon (no `paired` field -> legacy decision).
      native.getTerminalRemoteStatus.mockResolvedValue({
        type: "remoteSessionDetailsOk",
        details: null,
        legacyDirectSsh: false,
      });
      const legacyWatcher = await startTestWatcher(staleConnected);
      legacyWatcher.push({ state: "disconnected", generation: 0, failure: conflictFailure });

      legacyWatcher.restore(staleConnected);
      await vi.advanceTimersByTimeAsync(0);
      expect(native.getTerminalRemoteStatus).toHaveBeenCalledTimes(1);

      legacyWatcher.restore(staleConnected);
      legacyWatcher.restore(staleConnected);
      await vi.advanceTimersByTimeAsync(0);
      expect(native.getTerminalRemoteStatus).toHaveBeenCalledTimes(1);

      await vi.advanceTimersByTimeAsync(PAIRED_REMOTE_WATCHER_RETRY_INTERVAL_MS);
      expect(native.getTerminalRemoteStatus).toHaveBeenCalledTimes(2);

      legacyWatcher.restore(staleConnected);
      await vi.advanceTimersByTimeAsync(0);
      expect(native.getTerminalRemoteStatus).toHaveBeenCalledTimes(2);

      // A new push clears the throttle so a subsequent stale restore reads once again.
      legacyWatcher.push({ state: "disconnected", generation: 0, failure: conflictFailure });
      legacyWatcher.restore(staleConnected);
      await vi.advanceTimersByTimeAsync(0);
      expect(native.getTerminalRemoteStatus).toHaveBeenCalledTimes(3);
      legacyWatcher.stop();

      // 2. Reads that keep failing do not flood on store changes either.
      native.getTerminalRemoteStatus.mockReset();
      native.getTerminalRemoteStatus.mockRejectedValue(new Error("daemon busy"));
      const failingWatcher = await startTestWatcher(staleConnected);
      failingWatcher.push({ state: "disconnected", generation: 0, failure: conflictFailure });

      failingWatcher.restore(staleConnected);
      await vi.advanceTimersByTimeAsync(0);
      expect(native.getTerminalRemoteStatus).toHaveBeenCalledTimes(1);

      failingWatcher.restore(staleConnected);
      failingWatcher.restore(staleConnected);
      await vi.advanceTimersByTimeAsync(0);
      expect(native.getTerminalRemoteStatus).toHaveBeenCalledTimes(1);

      await vi.advanceTimersByTimeAsync(PAIRED_REMOTE_WATCHER_RETRY_INTERVAL_MS);
      expect(native.getTerminalRemoteStatus).toHaveBeenCalledTimes(2);
      failingWatcher.stop();
    });
  });

  it("loses the pane of a host without the capability after two complete lists", async () => {
    const result = await reportGone(pairedSession(), [], "REMOTE_SESSION_GONE", []);

    expect(result.owner.sessions).toHaveBeenCalledTimes(2);
    expect(result.session.backendUnavailableReason).toBe("remote_session_gone");
  });
});
