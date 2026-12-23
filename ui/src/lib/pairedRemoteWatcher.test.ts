import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  isRemoteSessionGoneCode,
  isTransientRemoteReconnectError,
  startPairedRemoteWatcher,
  type PairedRemoteWatcherProject,
} from "./pairedRemoteWatcher";
import type { ReachabilityState } from "./pairedHostReachability";
import type { TerminalRemoteStatus, TerminalSession } from "./types";
import type { LocalRecoveryAdmissionResult, WorkspaceAction, WorkspaceState } from "../state/workspaceStore";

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
  });

  it("classifies reboot/expiry codes and transient vs permanent reconnect errors", () => {
    expect(isRemoteSessionGoneCode("SESSION_EXPIRED")).toBe(true);
    expect(isRemoteSessionGoneCode("SESSION_NOT_FOUND")).toBe(true);
    expect(isRemoteSessionGoneCode("STALE_EPOCH")).toBe(true);
    expect(isRemoteSessionGoneCode("CONTROL_CONFLICT")).toBe(false);
    expect(isRemoteSessionGoneCode(null)).toBe(false);

    expect(isTransientRemoteReconnectError({ code: "HOST_UNAVAILABLE", message: "down" })).toBe(true);
    expect(isTransientRemoteReconnectError({ code: "TIMEOUT", message: "timed out" })).toBe(true);
    expect(isTransientRemoteReconnectError({ code: "IO_ERROR", message: "broken pipe" })).toBe(true);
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
    let onRefreshResult: ((result: LocalRecoveryAdmissionResult) => void) | null = null;
    const refreshPaired = vi.fn((_wsId: string, _sessId: string, onResult: (result: LocalRecoveryAdmissionResult) => void) => {
      onRefreshResult = onResult;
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
    onRefreshResult?.({ kind: "cancelled" });
    await vi.advanceTimersByTimeAsync(30_000);
    expect(refreshPaired).toHaveBeenCalledTimes(2);

    // When the retry resolves ready, the session returns to connected and subsequent ticks stop dialing.
    onRefreshResult?.({
      kind: "ready",
      session: { ...state.sessions["pane-1"], remoteConnectionState: "connected", remoteGeneration: 3 },
    });
    expect(state.sessions["pane-1"].remoteConnectionState).toBe("connected");
    expect(state.sessions["pane-1"].remoteGeneration).toBe(3);

    await vi.advanceTimersByTimeAsync(60_000);
    expect(refreshPaired).toHaveBeenCalledTimes(2);

    stop();
  });
});
