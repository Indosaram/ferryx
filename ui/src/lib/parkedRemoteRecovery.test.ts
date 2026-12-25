import { describe, expect, it, vi } from "vitest";
import { startParkedRemoteRecovery, type ParkedRemoteProject } from "./parkedRemoteRecovery";
import { createStandbyBackendSessionId } from "./sessionLifecycle";
import type { TerminalSession } from "./types";
import type { WorkspaceAction, WorkspaceState } from "../state/workspaceStore";

function session(id: string, workspaceId: string, overrides: Partial<TerminalSession> = {}): TerminalSession {
  return {
    id,
    workspaceId,
    cwd: "/repo",
    backendSessionId: `backend-${id}`,
    lifecycle: "working",
    remoteConnectionState: "reconnecting",
    ...overrides,
  } as TerminalSession;
}

function state(workspaceId: string, sessions: TerminalSession[]): WorkspaceState {
  return {
    workspaceId,
    worktrees: [],
    activeWorktreePath: null,
    layout: { activeTabId: null, tabs: [], layoutsByTabId: {} },
    unreadTabIds: {},
    unreadWorktreePaths: {},
    sessions: Object.fromEntries(sessions.map((s) => [s.id, s])),
  } as WorkspaceState;
}

function harness(projects: ParkedRemoteProject[], states: Record<string, WorkspaceState>, mounted = "local") {
  let mountedId = mounted;
  const listeners = new Set<() => void>();
  const sshStop = vi.fn();
  const pairedDispose = vi.fn();
  const pairedReady = new Map<string, (session: TerminalSession) => void>();
  const dispatch = vi.fn((_workspaceId: string, _action: WorkspaceAction) => undefined);
  const startSsh = vi.fn((_workspaceId: string, _sessions: TerminalSession[]) => sshStop);
  const refreshPaired = vi.fn((_workspaceId: string, sessionId: string, onReady: (session: TerminalSession) => void) => {
    pairedReady.set(sessionId, onReady);
    return pairedDispose;
  });
  const stop = startParkedRemoteRecovery({
    projects,
    isMounted: (workspaceId) => workspaceId === mountedId,
    getState: (workspaceId) => states[workspaceId] ?? null,
    dispatch,
    subscribe: (listener) => { listeners.add(listener); return () => listeners.delete(listener); },
    startSsh,
    refreshPaired,
  });
  const mount = (workspaceId: string) => {
    mountedId = workspaceId;
    for (const listener of listeners) listener();
  };
  return { stop, mount, startSsh, sshStop, refreshPaired, pairedDispose, pairedReady, dispatch, listeners };
}

describe("startParkedRemoteRecovery", () => {
  it("starts SSH reconciliation for each parked SSH project with only its live sessions", () => {
    const live = session("s1", "ssh:host");
    const exited = session("s2", "ssh:host", { lifecycle: "exited" });
    const { startSsh } = harness(
      [{ workspaceId: "local" }, { workspaceId: "ssh:host", target: { kind: "ssh" } }],
      { local: state("local", [session("l1", "local")]), "ssh:host": state("ssh:host", [live, exited]) },
    );
    expect(startSsh).toHaveBeenCalledTimes(1);
    expect(startSsh).toHaveBeenCalledWith("ssh:host", [live]);
  });

  it("skips the mounted project and projects with nothing to reconnect", () => {
    const { startSsh, refreshPaired } = harness(
      [
        { workspaceId: "ssh:mounted", target: { kind: "ssh" } },
        { workspaceId: "ssh:empty", target: { kind: "ssh" } },
      ],
      { "ssh:mounted": state("ssh:mounted", [session("s1", "ssh:mounted")]), "ssh:empty": state("ssh:empty", []) },
      "ssh:mounted",
    );
    expect(startSsh).not.toHaveBeenCalled();
    expect(refreshPaired).not.toHaveBeenCalled();
  });

  it("hands SSH reconciliation back when its project becomes mounted", () => {
    const { mount, sshStop } = harness(
      [{ workspaceId: "ssh:host", target: { kind: "ssh" } }],
      { "ssh:host": state("ssh:host", [session("s1", "ssh:host")]) },
    );
    mount("local-other");
    expect(sshStop).not.toHaveBeenCalled();
    mount("ssh:host");
    expect(sshStop).toHaveBeenCalledTimes(1);
    mount("local-other");
    expect(sshStop).toHaveBeenCalledTimes(1);
  });

  it("starts the paired retry only for disconnected sessions with a real backend", () => {
    const paired = "daemon:studio:site";
    const { refreshPaired } = harness(
      [{ workspaceId: paired, target: { kind: "pairedDaemon" } }],
      {
        [paired]: state(paired, [
          session("reconnecting", paired),
          session("disconnected", paired, { remoteConnectionState: "disconnected" }),
          session("connected", paired, { remoteConnectionState: "connected" }),
          session("standby", paired, { backendSessionId: createStandbyBackendSessionId("standby") }),
          session("no-backend", paired, { backendSessionId: null }),
          session("exited", paired, { lifecycle: "exited" }),
        ]),
      },
    );
    expect(refreshPaired.mock.calls.map(([workspaceId, sessionId]) => [workspaceId, sessionId])).toEqual([
      [paired, "reconnecting"],
      [paired, "disconnected"],
    ]);
  });

  it("writes a ready paired session back into its own project", () => {
    const paired = "daemon:studio:site";
    const states = { [paired]: state(paired, [session("p1", paired)]) };
    const { pairedReady, dispatch } = harness([{ workspaceId: paired, target: { kind: "pairedDaemon" } }], states);
    const ready = session("p1", paired, { remoteConnectionState: "connected", remoteGeneration: 3 });
    pairedReady.get("p1")?.(ready);
    expect(dispatch).toHaveBeenCalledWith(paired, {
      type: "RESTORE_WORKSPACE",
      state: { ...states[paired], sessions: { p1: ready } },
    });
  });

  it("ignores a ready result for a session the project no longer holds", () => {
    const paired = "daemon:studio:site";
    const states: Record<string, WorkspaceState> = { [paired]: state(paired, [session("p1", paired)]) };
    const { pairedReady, dispatch } = harness([{ workspaceId: paired, target: { kind: "pairedDaemon" } }], states);
    states[paired] = state(paired, []);
    pairedReady.get("p1")?.(session("p1", paired, { remoteConnectionState: "connected" }));
    expect(dispatch).not.toHaveBeenCalled();
  });

  it("disposes every paired retry once on mount and ignores queued callbacks after handoff", () => {
    // Given two parked sessions and another parked workspace.
    const paired = "daemon:studio:site";
    const other = "daemon:other:site";
    const h = harness(
      [{ workspaceId: paired }, { workspaceId: other }],
      { [paired]: state(paired, [session("p1", paired), session("p2", paired)]), [other]: state(other, [session("p3", other)]) },
    );
    // When the first workspace mounts, then becomes parked again.
    h.mount(paired);
    h.mount("local-other");
    h.pairedReady.get("p1")?.(session("p1", paired, { remoteConnectionState: "connected" }));
    h.pairedReady.get("p2")?.(session("p2", paired, { remoteConnectionState: "connected" }));
    // Then ownership remains handed off while the other workspace remains active.
    expect(h.pairedDispose).toHaveBeenCalledTimes(2);
    expect(h.dispatch).not.toHaveBeenCalled();
    h.stop();
    h.stop();
    expect(h.pairedDispose).toHaveBeenCalledTimes(3);
  });

  it("ignores a queued paired callback after stop", () => {
    // Given a pending paired recovery callback.
    const paired = "daemon:studio:site";
    const h = harness([{ workspaceId: paired }], { [paired]: state(paired, [session("p1", paired)]) });
    // When the owner stops before callback delivery.
    h.stop();
    h.pairedReady.get("p1")?.(session("p1", paired, { remoteConnectionState: "connected" }));
    // Then no state restoration is dispatched.
    expect(h.dispatch).not.toHaveBeenCalled();
  });

  it("stop ends every SSH reconciliation, paired retry and the mount subscription", () => {
    const paired = "daemon:studio:site";
    const { stop, sshStop, pairedDispose, listeners } = harness(
      [
        { workspaceId: "ssh:host", target: { kind: "ssh" } },
        { workspaceId: paired, target: { kind: "pairedDaemon" } },
      ],
      { "ssh:host": state("ssh:host", [session("s1", "ssh:host")]), [paired]: state(paired, [session("p1", paired)]) },
    );
    stop();
    expect(sshStop).toHaveBeenCalledTimes(1);
    expect(pairedDispose).toHaveBeenCalledTimes(1);
    expect(listeners.size).toBe(0);
  });

  it("retries a parked paired refresh after a cancelled timeout until ready or mounted", async () => {
    vi.useFakeTimers();
    try {
      const paired = "daemon:studio:site";
      const states = { [paired]: state(paired, [session("p1", paired)]) };
      let mounted = "local";
      const listeners = new Set<() => void>();
      const cancelCallbacks: Array<() => void> = [];
      const refreshPaired = vi.fn((
        _workspaceId: string,
        _sessionId: string,
        _onReady: (s: TerminalSession) => void,
        onCancelled?: () => void,
      ) => {
        if (onCancelled) cancelCallbacks.push(onCancelled);
        return () => undefined;
      });
      const stop = startParkedRemoteRecovery({
        projects: [{ workspaceId: paired, target: { kind: "pairedDaemon" } }],
        isMounted: (ws) => ws === mounted,
        getState: (ws) => states[ws as keyof typeof states] ?? null,
        dispatch: vi.fn(),
        subscribe: (listener) => { listeners.add(listener); return () => listeners.delete(listener); },
        startSsh: vi.fn(() => () => undefined),
        refreshPaired,
        pairedRetryIntervalMs: 30_000,
      });

      expect(refreshPaired).toHaveBeenCalledTimes(1);
      // First 15s admission times out ("cancelled") while the host is still offline.
      cancelCallbacks.shift()?.();
      await vi.advanceTimersByTimeAsync(29_999);
      expect(refreshPaired).toHaveBeenCalledTimes(1);
      await vi.advanceTimersByTimeAsync(1);
      expect(refreshPaired).toHaveBeenCalledTimes(2);

      // Mounting the workspace cancels any queued retry timer cleanly.
      cancelCallbacks.shift()?.();
      mounted = paired;
      for (const listener of listeners) listener();
      await vi.advanceTimersByTimeAsync(60_000);
      expect(refreshPaired).toHaveBeenCalledTimes(2);
      stop();
    } finally {
      vi.useRealTimers();
    }
  });

  it("starts parked SSH recovery when an initially mounted SSH workspace is switched away from", () => {
    const sshWs = "ssh:host-a";
    let mounted = sshWs;
    const listeners = new Set<() => void>();
    const sshStop = vi.fn();
    const startSsh = vi.fn(() => sshStop);
    const states = { [sshWs]: state(sshWs, [session("s1", sshWs)]) };

    const stop = startParkedRemoteRecovery({
      listProjects: () => [{ workspaceId: sshWs, target: { kind: "ssh" } }],
      isMounted: (ws) => ws === mounted,
      getState: (ws) => states[ws as keyof typeof states] ?? null,
      dispatch: vi.fn(),
      subscribe: (listener) => { listeners.add(listener); return () => listeners.delete(listener); },
      startSsh,
      refreshPaired: vi.fn(() => () => undefined),
    });

    // Mounted at boot: parked SSH recovery does not run yet.
    expect(startSsh).not.toHaveBeenCalled();

    // User switches to local workspace -> SSH workspace becomes parked and starts recovering.
    mounted = "local";
    for (const listener of listeners) listener();
    expect(startSsh).toHaveBeenCalledTimes(1);

    // User switches back to SSH workspace -> parked SSH recovery hands back cleanly.
    mounted = sshWs;
    for (const listener of listeners) listener();
    expect(sshStop).toHaveBeenCalledTimes(1);

    stop();
  });

  it("starts one SSH recovery when starting it notifies the snapshot subscription", () => {
    const sshWs = "ssh:host";
    const { mount, startSsh, sshStop, listeners } = harness(
      [{ workspaceId: sshWs, target: { kind: "ssh" } }],
      { [sshWs]: state(sshWs, [session("s1", sshWs), session("s2", sshWs)]) },
      sshWs,
    );
    // Like startSshRecovery, which clears each session's retry pause while it is being started.
    startSsh.mockImplementation((_workspaceId, sessions) => {
      for (const _session of sessions) for (const listener of listeners) listener();
      return sshStop;
    });

    mount("local");
    expect(startSsh).toHaveBeenCalledTimes(1);
    expect(sshStop).not.toHaveBeenCalled();

    mount(sshWs);
    expect(sshStop).toHaveBeenCalledTimes(1);
  });

  it("applies a snapshot change that arrives while SSH recovery is starting", () => {
    const sshWs = "ssh:host";
    const { mount, startSsh, sshStop } = harness(
      [{ workspaceId: sshWs, target: { kind: "ssh" } }],
      { [sshWs]: state(sshWs, [session("s1", sshWs)]) },
      sshWs,
    );
    startSsh.mockImplementation(() => {
      mount(sshWs);
      return sshStop;
    });

    mount("local");
    expect(startSsh).toHaveBeenCalledTimes(1);
    expect(sshStop).toHaveBeenCalledTimes(1);
  });

  it("syncs SSH projects again after a start that threw", () => {
    const sshWs = "ssh:host";
    const { mount, startSsh } = harness(
      [{ workspaceId: sshWs, target: { kind: "ssh" } }],
      { [sshWs]: state(sshWs, [session("s1", sshWs)]) },
      sshWs,
    );
    startSsh.mockImplementationOnce(() => {
      throw new Error("start failed");
    });

    expect(() => mount("local")).toThrow("start failed");
    mount("local");
    expect(startSsh).toHaveBeenCalledTimes(2);
  });
});
