import { describe, expect, it } from "vitest";
import { workspaceReducer, type WorkspaceState } from "./workspaceStore";
import { createLayoutState } from "./layout";

describe("SSH same-process reattachment", () => {
  it("preserves agent identity, activity and pane layout when the stable backend is reattached", () => {
    const state: WorkspaceState = {
      workspaceId: "ssh:host-one:project",
      worktrees: [],
      activeWorktreePath: "/srv/project",
      sessions: {
        pane: {
          id: "pane",
          workspaceId: "ssh:host-one:project",
          cwd: "/srv/project",
          worktreePath: "/srv/project",
          worktree: null,
          backendSessionId: "stable-backend",
          lifecycle: "exited",
          agentType: "claude",
          agentSessionId: "remote-agent-session",
          providerSession: { key: "session_id", id: "remote-agent-session" },
          daemonEpoch: "old-local-epoch",
          lastOutputSequence: "44",
        },
      },
      layout: {
        tabs: [{ id: "tab", sessionId: "pane", label: "SSH" }],
        activeTabId: "tab",
        primaryTabId: "tab",
        secondaryTabId: null,
        split: "none",
        layoutsByTabId: {
          tab: {
            root: { type: "leaf", leafId: "leaf" },
            activeLeafId: "leaf",
            expandedLeafId: null,
            sessionIdsByLeafId: { leaf: "pane" },
          },
        },
      },
      activityBySessionId: {
        pane: { state: "working", title: "Claude", isAgent: true, agentType: "claude" },
      },
      unreadTabIds: {},
      unreadWorktreePaths: {},
    };

    const rebound = workspaceReducer(state, {
      type: "REBIND_SESSION_BACKEND",
      sessionId: "pane",
      backendSessionId: "stable-backend",
      daemonEpoch: "new-local-epoch",
      cwd: "/srv/project",
    });

    expect(rebound.sessions.pane).toMatchObject({
      id: "pane",
      backendSessionId: "stable-backend",
      lifecycle: "running",
      daemonEpoch: "new-local-epoch",
      lastOutputSequence: null,
      agentType: "claude",
      agentSessionId: "remote-agent-session",
      providerSession: { key: "session_id", id: "remote-agent-session" },
    });
    expect(rebound.layout).toBe(state.layout);
    expect(rebound.activityBySessionId?.pane).toEqual(state.activityBySessionId?.pane);
  });

  it("preserves remote generation and failure details on SESSION_REMOTE_STATUS disconnection event", () => {
    const state: WorkspaceState = {
      workspaceId: "ssh:host-one:project",
      worktrees: [],
      activeWorktreePath: "/srv/project",
      sessions: {
        pane: {
          id: "pane",
          workspaceId: "ssh:host-one:project",
          cwd: "/srv/project",
          worktreePath: "/srv/project",
          worktree: null,
          backendSessionId: "active-backend",
          lifecycle: "working",
          remoteGeneration: 7,
          remoteConnectionState: "connected",
        },
      },
      layout: {
        tabs: [{ id: "tab", sessionId: "pane", label: "SSH" }],
        activeTabId: "tab",
        primaryTabId: "tab",
        secondaryTabId: null,
        split: "none",
        layoutsByTabId: {},
      },
      unreadTabIds: {},
      unreadWorktreePaths: {},
    };

    const disconnected = workspaceReducer(state, {
      type: "SESSION_REMOTE_STATUS",
      status: {
        sessionId: "active-backend",
        state: "disconnected",
        generation: 7,
        failure: { kind: "network", message: "Remote terminal control connection timed out" },
        replayGap: null,
      },
    });

    expect(disconnected.sessions.pane).toMatchObject({
      id: "pane",
      backendSessionId: "active-backend",
      remoteConnectionState: "disconnected",
      remoteGeneration: 7,
      remoteFailure: { kind: "network", message: "Remote terminal control connection timed out" },
    });

    const exhausted = workspaceReducer(state, {
      type: "SESSION_REMOTE_STATUS",
      status: { sessionId: "active-backend", state: "expired", generation: 7,
        failure: { kind: "transport", message: "unreachable" }, replayGap: null },
    });
    expect(exhausted.sessions.pane.backendSessionId).toBe("active-backend");

    const gone = workspaceReducer(state, {
      type: "SESSION_REMOTE_STATUS",
      status: { sessionId: "active-backend", state: "expired", generation: 7,
        failure: { kind: "expired", message: "target exited" }, replayGap: null },
    });
    expect(gone.sessions.pane.backendSessionId).toBe("standby:pane");
    expect(gone.layout).toBe(state.layout);
  });

  it.each([
    ["a paired proxy keeps its machine's epoch", "daemon-session:proxy", "target", "12"],
    ["an SSH session takes the serving daemon's epoch", "active-backend", "serving", null],
  ])("SESSION_REMOTE_STATUS: %s", (_label, backendSessionId, daemonEpoch, lastOutputSequence) => {
    const state: WorkspaceState = {
      workspaceId: "ssh:host-one:project", worktrees: [], activeWorktreePath: "/srv/project",
      sessions: { pane: { id: "pane", workspaceId: "ssh:host-one:project", cwd: "/srv/project", worktree: null,
        backendSessionId, lifecycle: "working", daemonEpoch: "target", lastOutputSequence: "12" } },
      layout: createLayoutState(), unreadTabIds: {}, unreadWorktreePaths: {},
    };
    const next = workspaceReducer(state, { type: "SESSION_REMOTE_STATUS", daemonEpoch: "serving",
      status: { sessionId: backendSessionId, state: "connected", generation: 3, failure: null, replayGap: null } });
    expect(next.sessions.pane).toMatchObject({ remoteConnectionState: "connected", daemonEpoch, lastOutputSequence });
  });

  it("keeps the state identity when SESSION_REMOTE_STATUS repeats the published status", () => {
    const state: WorkspaceState = {
      workspaceId: "ssh:host-one:project", worktrees: [], activeWorktreePath: "/srv/project",
      sessions: { pane: { id: "pane", workspaceId: "ssh:host-one:project", cwd: "/srv/project", worktree: null,
        backendSessionId: "active-backend", lifecycle: "working", daemonEpoch: "epoch" } },
      layout: createLayoutState(), unreadTabIds: {}, unreadWorktreePaths: {},
    };
    const action = { type: "SESSION_REMOTE_STATUS" as const, daemonEpoch: "epoch",
      status: { sessionId: "active-backend", state: "disconnected" as const, generation: 3,
        failure: { kind: "network" as const, message: "timed out" }, replayGap: null } };
    const first = workspaceReducer(state, action);
    expect(first).not.toBe(state);
    expect(workspaceReducer(first, { ...action, status: { ...action.status, failure: { ...action.status.failure } } })).toBe(first);
    const next = workspaceReducer(first, { ...action, status: { ...action.status, generation: 4 } });
    expect(next).not.toBe(first);
    expect(next.sessions.pane.remoteGeneration).toBe(4);
  });

  it("ignores stale SESSION_BACKEND_UNAVAILABLE with backendSessionId: null when session is already bound", () => {
    const state: WorkspaceState = {
      workspaceId: "ssh:host-one:project",
      worktrees: [],
      activeWorktreePath: "/srv/project",
      sessions: {
        pane: {
          id: "pane",
          workspaceId: "ssh:host-one:project",
          cwd: "/srv/project",
          worktreePath: "/srv/project",
          worktree: null,
          backendSessionId: "reconnected-backend",
          lifecycle: "working",
          remoteConnectionState: "connected",
        },
      },
      layout: {
        tabs: [{ id: "tab", sessionId: "pane", label: "SSH" }],
        activeTabId: "tab",
        primaryTabId: "tab",
        secondaryTabId: null,
        split: "none",
        layoutsByTabId: {},
      },
      unreadTabIds: {},
      unreadWorktreePaths: {},
    };

    const result = workspaceReducer(state, {
      type: "SESSION_BACKEND_UNAVAILABLE",
      sessionId: "pane",
      backendSessionId: null,
      reason: "Stale split spawn failure",
    });

    // Must be ignored: session is already bound to reconnected-backend
    expect(result.sessions.pane.backendSessionId).toBe("reconnected-backend");
    expect(result.sessions.pane.lifecycle).toBe("working");
    expect(result.sessions.pane.remoteConnectionState).toBe("connected");
  });

  it("clears recovering recoveryState when SESSION_REMOTE_STATUS reports connected and stays idempotent on repeat", () => {
    const state: WorkspaceState = {
      workspaceId: "ssh:host-one:project",
      worktrees: [],
      activeWorktreePath: "/srv/project",
      sessions: {
        pane: {
          id: "pane",
          workspaceId: "ssh:host-one:project",
          cwd: "/srv/project",
          worktreePath: "/srv/project",
          worktree: null,
          backendSessionId: "active-backend",
          lifecycle: "working",
          remoteGeneration: 4,
          remoteConnectionState: "disconnected",
          recoveryState: { phase: "recovering", reason: "Owner daemon unavailable" },
          backendUnavailableReason: "Owner daemon unavailable",
          reconnectLifecycle: "failed",
          reconnectError: { code: "DAEMON_UNAVAILABLE", message: "Owner daemon unavailable" },
        },
      },
      layout: createLayoutState(),
      unreadTabIds: {},
      unreadWorktreePaths: {},
    };

    const action = {
      type: "SESSION_REMOTE_STATUS" as const,
      status: {
        sessionId: "active-backend",
        state: "connected" as const,
        generation: 5,
        failure: null,
        replayGap: null,
      },
    };

    const connected = workspaceReducer(state, action);
    expect(connected.sessions.pane).toMatchObject({
      remoteConnectionState: "connected",
      remoteGeneration: 5,
      lifecycle: "running",
      recoveryState: null,
      backendUnavailableReason: null,
      reconnectLifecycle: "idle",
      reconnectError: null,
    });
    expect(workspaceReducer(connected, action)).toBe(connected);
  });
});
