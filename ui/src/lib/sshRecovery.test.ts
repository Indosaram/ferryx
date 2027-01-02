import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { askAboutLastSession, coalesceListCalls, SSH_AUTO_RETRY_LIMIT, SSH_MISSING_CONFIRMATIONS, SSH_PAUSED_PROBE_INTERVAL_MS, startSshRecovery } from "./sshRecovery";
import { deserializeWorkspaceState, serializeWorkspaceState } from "./sessionPersistence";
import { workspaceReducer, type WorkspaceState } from "../state/workspaceStore";
import { createLayoutState } from "../state/layout";
import type { RemoteConnectionState, RemoteSessionStatusResponse, TerminalRemoteStatus } from "./types";
import type { RecoveryClock, RecoveryOutcome } from "./sessionRecovery";
import { REMOTE_SESSION_GONE_REASON } from "./sessionLifecycle";
import { isOpenElsewhere } from "./recoveryReasonCopy";
import { paneContinuityNotice } from "./paneContinuity";

describe("SSH recovery", () => {
  const session = { id: "pane", workspaceId: "ssh:host:project", cwd: "/srv", worktree: null,
    backendSessionId: "stable", lifecycle: "running" as const, daemonEpoch: "old",
    agentType: "claude", agentSessionId: "agent-owned", providerSession: { key: "session_id" as const, id: "agent-owned" } };
  const sshAuthority: Pick<TerminalRemoteStatus, "daemonEpoch" | "incarnation" | "target"> = {
    daemonEpoch: "new",
    incarnation: "stable-incarnation",
    target: { kind: "ssh", hostId: "host" },
  };

  it("retains stable identity on lifecycle loss and accepts remote status without replacing the pane", () => {
    const state: WorkspaceState = { worktrees: [], activeWorktreePath: "/srv", layout: createLayoutState(), sessions: { pane: session } };
    const lost = workspaceReducer(state, { type: "SESSION_LIFECYCLE", backendSessionId: "stable", lifecycle: "exited" });
    expect(lost.sessions.pane.backendSessionId).toBe("stable");
    const recovered = workspaceReducer(lost, { type: "SESSION_REMOTE_STATUS", status: { ...sshAuthority, sessionId: "stable", state: "connected", generation: 2, failure: null, replayGap: null }, daemonEpoch: "new" });
    expect(recovered.sessions.pane).toMatchObject({ ...session, daemonEpoch: "new", remoteGeneration: 2, remoteConnectionState: "connected" });
    expect(recovered.layout).toBe(state.layout);
  });

  it("applies events again after a refused close resumes the session", async () => {
    let emit: (status: any) => void = () => {};
    const dispatch = vi.fn();
    const recovery = startSshRecovery({ sessions: [session], dispatch,
      subscribe: async handler => { emit = handler; return () => {}; },
      // A pane reported lost is finished for good, so the close has to start from a live one.
      status: async () => ({ type: "remoteSessionDetailsOk", legacyDirectSsh: false,
        details: { state: "connected", generation: 6, failure: null, replayGap: null } }) as any,
      list: async () => [{ sessionId: "stable", daemonEpoch: "new" }],
      onError: error => { throw error; },
    });
    await recovery.ready;
    const event = { ...sshAuthority, sessionId: "stable", state: "connected" as const, failure: null, replayGap: null };
    const resume = recovery.suspendSession("stable");
    dispatch.mockClear();
    emit({ ...event, generation: 7 });
    expect(dispatch).not.toHaveBeenCalled();
    resume();
    emit({ ...event, generation: 8 });
    expect(dispatch.mock.calls.at(-1)?.[0]).toMatchObject({ status: { state: "connected", generation: 8 } });
    recovery.stop();
  });

  it("subscribes before querying, ignores a stale query after an event, and reconciles epoch", async () => {
    let emit: (status: any) => void = () => {};
    let resolve!: (value: any) => void;
    const query = new Promise<any>(r => { resolve = r; });
    const dispatch = vi.fn();
    const dispose = vi.fn();
    const recovery = startSshRecovery({ sessions: [session], dispatch,
      subscribe: async handler => { emit = handler; return dispose; },
      status: vi.fn(() => query), list: async () => [{ sessionId: "stable", daemonEpoch: "new" }],
      onError: error => { throw error; },
    });
    await recovery.subscribed;
    emit({ ...sshAuthority, sessionId: "stable", state: "connected", generation: 2, failure: null, replayGap: null });
    resolve({ type: "remoteSessionDetailsOk", details: null, legacyDirectSsh: true });
    await recovery.ready;
    expect(dispatch.mock.calls.some(([action]) => action.status.state === "legacyLost")).toBe(false);
    expect(dispatch.mock.calls.at(-1)?.[0]).toMatchObject({ daemonEpoch: "new", status: { state: "connected" } });
    recovery.stop();
    expect(dispose).toHaveBeenCalledOnce();
  });

  it("publishes a repeated identical status once and re-lists only on a transition", async () => {
    let emit: (status: TerminalRemoteStatus) => Promise<void> | void = () => {};
    const dispatch = vi.fn();
    const list = vi.fn(async () => [{ sessionId: "stable", daemonEpoch: "new" }]);
    const recovery = startSshRecovery({ sessions: [session], dispatch,
      subscribe: async handler => { emit = handler; return () => {}; },
      status: () => new Promise<RemoteSessionStatusResponse>(() => {}),
      list, onError: error => { throw error; },
    });
    await recovery.subscribed;
    const connected: TerminalRemoteStatus = { ...sshAuthority, sessionId: "stable", state: "connected", generation: 3, failure: null, replayGap: null };
    for (let i = 0; i < 100; i++) await emit({ ...connected });
    await vi.waitFor(() => expect(dispatch).toHaveBeenCalledTimes(2));
    expect(dispatch.mock.calls.every(([action]) => action.status.generation === 3)).toBe(true);
    expect(list).toHaveBeenCalledTimes(1);

    await emit({ ...connected, generation: 4 });
    await vi.waitFor(() => expect(list).toHaveBeenCalledTimes(2));
    expect(dispatch.mock.calls.at(-1)?.[0]).toMatchObject({ daemonEpoch: "new", status: { generation: 4 } });
    recovery.stop();
  });

  it.each([null, [], [{ sessionId: "stable", daemonEpoch: "new", running: false }]])("restores SSH identity without treating list availability or epoch as process loss: %j", live => {
    const layout = createLayoutState();
    layout.tabs = [{ id: "tab", sessionId: "pane", label: "SSH" }];
    const state: WorkspaceState = { workspaceId: session.workspaceId, worktrees: [], activeWorktreePath: "/srv", layout, sessions: { pane: session } };
    const saved = serializeWorkspaceState(session.workspaceId, "/srv", state);
    const restored = deserializeWorkspaceState(session.workspaceId, saved, live)!;
    expect(restored.sessions.pane).toMatchObject({ backendSessionId: "stable", agentSessionId: "agent-owned", providerSession: session.providerSession });
    expect(restored.sessions.pane.remoteConnectionState).toBe("reconnecting");
    expect(restored.layout.tabs[0].id).toBe("tab");
  });

  it("keeps genuine expired loss distinct from a transport outage", () => {
    const state: WorkspaceState = { worktrees: [], activeWorktreePath: "/srv",
      layout: createLayoutState(), 
      sessions: { pane: session } };
    const status = { ...sshAuthority, sessionId: "stable", state: "expired" as const, generation: 3,
      replayGap: null };
    const failure = { kind: "expired" as const, message: "Remote target exited" };
    const next = workspaceReducer(state, { type: "SESSION_REMOTE_STATUS",
      status: { ...status, failure } });
    // A confirmed target exit keeps the pane and its agent on a standby backend for a resume on
    // the same host; it never reuses the dead remote backend id.
    expect(next.sessions.pane).toMatchObject({
      backendSessionId: "standby:pane", lifecycle: "exited", processState: "standby",
      backendUnavailableReason: REMOTE_SESSION_GONE_REASON, remoteFailure: failure,
      agentSessionId: "agent-owned", providerSession: session.providerSession,
    });
    expect(next.layout).toBe(state.layout);

    // Retry exhaustion also reports `expired`, but its transport failure proves nothing about
    // the remote process, so the pane keeps its remote backend.
    const exhausted = workspaceReducer(state, { type: "SESSION_REMOTE_STATUS",
      status: { ...status, failure: { kind: "transport", message: "unreachable" } } });
    expect(exhausted.sessions.pane).toMatchObject({ backendSessionId: "stable",
      lifecycle: session.lifecycle, remoteConnectionState: "expired",
      agentSessionId: "agent-owned" });
  });

  it.each([
    ["a recorded end", "restored", true, "ended"],
    ["no record", "restored", false, "lost"],
    ["a restore that lost the pane", "restoring", false, "lost"],
    ["a failed restore", "failed", false, "kept"],
  ] as const)("settles an owned pane with %s", (_case, continuity, endRecorded, outcome) => {
    const owned = { ...session, continuity: { state: continuity, owned: true } };
    const state: WorkspaceState = { worktrees: [], activeWorktreePath: "/srv", layout: createLayoutState(),
      sessions: { pane: owned } };
    const next = workspaceReducer(state, endRecorded
      ? { type: "REMOTE_SESSION_GONE", sessionId: "pane", backendSessionId: "stable", endRecorded }
      : { type: "SESSION_REMOTE_STATUS", status: { ...sshAuthority, sessionId: "stable", state: "expired",
          generation: 3, replayGap: null, failure: { kind: "expired", message: "Remote target exited" } } });

    expect(next.sessions.pane).toMatchObject({
      ended: { backendSessionId: "stable", backendUnavailableReason: null,
        continuity: { state: "none", owned: true, reason: "endedByOwner" } },
      lost: { backendSessionId: "standby:pane", backendUnavailableReason: REMOTE_SESSION_GONE_REASON, continuity: null },
      kept: { backendSessionId: "stable", continuity: owned.continuity },
    }[outcome]);
  });

  it.each([
    ["legacyLost", null],
    ["expired", null],
  ] as const)("does not read %s with failure %j as process loss", (stateName, failure) => {
    const state: WorkspaceState = { worktrees: [], activeWorktreePath: "/srv",
      layout: createLayoutState(), 
      sessions: { pane: session } };
    const next = workspaceReducer(state, { type: "SESSION_REMOTE_STATUS", status: {
      ...sshAuthority, sessionId: "stable", state: stateName, generation: 3, failure,
      replayGap: null,
    } });
    // Only an `expired` target failure proves the remote process exited. A legacy direct SSH
    // session merely cannot be reattached; it keeps its backend so the pane shows that state.
    expect(next.sessions.pane).toMatchObject({ backendSessionId: "stable",
      lifecycle: session.lifecycle, remoteConnectionState: stateName,
      agentSessionId: "agent-owned" });
  });

  it("treats an unknown-to-this-daemon session as recoverable rather than dead", () => {
    const state: WorkspaceState = { worktrees: [], activeWorktreePath: "/srv", layout: createLayoutState(), sessions: { pane: session } };
    const next = workspaceReducer(state, { type: "SESSION_REMOTE_STATUS", status: { ...sshAuthority, sessionId: "stable", state: "missing", generation: 3, failure: null, replayGap: null } });
    expect(next.sessions.pane).toMatchObject({ backendSessionId: "stable", lifecycle: session.lifecycle, remoteConnectionState: "missing", agentSessionId: "agent-owned" });
  });

  it("turns a confirmed missing session into a standby pane that resumes on the same host", () => {
    const state: WorkspaceState = { worktrees: [], activeWorktreePath: "/srv", layout: createLayoutState(), sessions: { pane: session } };
    const failure = { kind: "missing" as const, message: "This machine no longer has the session" };
    const next = workspaceReducer(state, { type: "SESSION_REMOTE_STATUS", status: { ...sshAuthority, sessionId: "stable", state: "expired", generation: 0, failure, replayGap: null } });
    expect(next.sessions.pane).toMatchObject({
      backendSessionId: "standby:pane", lifecycle: "exited", processState: "standby",
      backendUnavailableReason: REMOTE_SESSION_GONE_REASON, remoteFailure: failure,
      agentSessionId: "agent-owned", providerSession: session.providerSession,
    });
  });

  it("keeps the target's continuity, so the client does not resume a pane the target restores", () => {
    const state: WorkspaceState = { worktrees: [], activeWorktreePath: "/srv", layout: createLayoutState(), sessions: { pane: session } };
    const next = workspaceReducer(state, { type: "REBIND_SESSION_BACKEND", sessionId: "pane", backendSessionId: "restored",
      clearAgent: false, continuity: { state: "restored", owned: true } });
    expect(next.sessions.pane.continuity).toEqual({ state: "restored", owned: true });
  });

  it("does not preserve agent references when an arbitrary different SSH backend is assigned", () => {
    const state: WorkspaceState = { worktrees: [], activeWorktreePath: "/srv", layout: createLayoutState(), sessions: { pane: session } };
    const next = workspaceReducer(state, { type: "REBIND_SESSION_BACKEND", sessionId: "pane", backendSessionId: "different" });
    expect(next.sessions.pane).toMatchObject({ agentType: null, agentSessionId: null, providerSession: null });
  });

  it("reports temporary status failure without declaring the target missing", async () => {
    const error = new Error("daemon unavailable");
    const dispatch = vi.fn();
    const onError = vi.fn();
    const recovery = startSshRecovery({ sessions: [session], dispatch, onError,
      subscribe: async () => () => {}, status: async () => { throw error; },
    });
    await recovery.ready;
    expect(dispatch).not.toHaveBeenCalled();
    expect(onError).toHaveBeenCalledWith(error);
    recovery.stop();
  });

  it("queries restored sessions automatically and reconciles the daemon epoch", async () => {
    const dispatch = vi.fn();
    const recovery = startSshRecovery({ sessions: [session], dispatch, onError: error => { throw error; },
      subscribe: async () => () => {},
      status: async () => ({ type: "remoteSessionDetailsOk", legacyDirectSsh: false,
        details: { ...sshAuthority, state: "connected", generation: 4, failure: null, replayGap: null, attempts: 0, pid: 10,
          descriptor: { backendSessionId: "stable", target: { hostId: "h", ownerId: "o", backendSessionId: "remote", epoch: "1" }, config: {}, clientRequestId: "request", remoteCursor: "0", cols: 80, rows: 24 } } }),
      list: async () => [{ sessionId: "stable", daemonEpoch: "new" }],
    });
    await recovery.ready;
    expect(dispatch.mock.calls.at(-1)?.[0]).toMatchObject({ type: "SESSION_REMOTE_STATUS", daemonEpoch: "new", status: { sessionId: "stable", state: "connected", generation: 4 } });
    recovery.stop();
  });

  it("retries once and dispatches the re-probed status when the daemon does not know the session", async () => {
    const dispatch = vi.fn();
    const retry = vi.fn(async () => ({ type: "retryRemoteSessionOk" as const }));
    const connected = { type: "remoteSessionDetailsOk" as const, legacyDirectSsh: false,
      details: { ...sshAuthority, state: "connected" as const, generation: 7, failure: null, replayGap: null, attempts: 1, pid: 42,
        descriptor: { backendSessionId: "stable", target: { hostId: "h", ownerId: "o", backendSessionId: "remote", epoch: "1" }, config: {}, clientRequestId: "request", remoteCursor: "0", cols: 80, rows: 24 } } };
    const status = vi.fn()
      .mockResolvedValueOnce({ type: "remoteSessionDetailsOk", details: null, legacyDirectSsh: false })
      .mockResolvedValueOnce(connected);
    const recovery = startSshRecovery({ sessions: [session], dispatch, onError: error => { throw error; },
      subscribe: async () => () => {}, status: status as any, retry,
      list: async () => [{ sessionId: "stable", daemonEpoch: "new" }],
    });
    await recovery.ready;
    expect(retry).toHaveBeenCalledWith("stable");
    expect(dispatch.mock.calls.some(([action]) => action.status.state === "missing")).toBe(false);
    expect(dispatch.mock.calls.at(-1)?.[0]).toMatchObject({ type: "SESSION_REMOTE_STATUS", daemonEpoch: "new", status: { sessionId: "stable", state: "connected", generation: 7 } });
    recovery.stop();
  });

  it("swallows a structured retry failure and still applies the re-probed status", async () => {
    const dispatch = vi.fn();
    const retry = vi.fn(async () => { throw { code: "IO_ERROR", message: "daemon busy", details: {} }; });
    const status = vi.fn()
      .mockResolvedValue({ type: "remoteSessionDetailsOk", details: null, legacyDirectSsh: false });
    const onError = vi.fn();
    const recovery = startSshRecovery({ sessions: [session], dispatch, onError,
      subscribe: async () => () => {}, status: status as any, retry,
      list: async () => [{ sessionId: "stable", daemonEpoch: "new" }],
    });
    await recovery.ready;
    expect(retry).toHaveBeenCalled();
    expect(onError).not.toHaveBeenCalled();
    expect(dispatch.mock.calls.at(-1)?.[0]).toMatchObject({ type: "SESSION_REMOTE_STATUS", status: { sessionId: "stable", state: "missing" } });
    recovery.stop();
  });

  it.each([
    ["the end its machine recorded", { state: "expired" as const, endedOnTarget: "ended" as const }, { kind: "ended" }],
    ["an expired session", { state: "expired" as const }, { kind: "expired" }],
    ["a session that still runs", { state: "connected" as const }, { kind: "running", sessionId: "last" }],
    ["a session nobody knows", null, { kind: "unknown" }],
  ])("tells %s from the others when asked about a pane's last session", async (_case, answer, expected) => {
    const paired = answer && { generation: 0, failure: null, ...answer };
    await expect(askAboutLastSession("last", async () => ({
      type: "remoteSessionDetailsOk", details: null, legacyDirectSsh: false, paired,
    }))).resolves.toEqual(expected);
  });

  it("does not retry a legacy direct SSH session", async () => {
    const dispatch = vi.fn();
    const retry = vi.fn(async () => undefined);
    const recovery = startSshRecovery({ sessions: [session], dispatch, onError: error => { throw error; },
      subscribe: async () => () => {},
      status: async () => ({ type: "remoteSessionDetailsOk", details: null, legacyDirectSsh: true }),
      retry, list: async () => [{ sessionId: "stable", daemonEpoch: "new" }],
    });
    await recovery.ready;
    expect(retry).not.toHaveBeenCalled();
    expect(dispatch.mock.calls.at(-1)?.[0]).toMatchObject({ status: { state: "legacyLost" } });
    recovery.stop();
  });

  it("reads a pane on the SSH target's own daemon from its proxy status", async () => {
    const dispatch = vi.fn();
    const retry = vi.fn(async () => undefined);
    const recovery = startSshRecovery({ sessions: [session], dispatch, onError: error => { throw error; },
      subscribe: async () => () => {},
      status: async () => ({ type: "remoteSessionDetailsOk", details: null, legacyDirectSsh: false,
        paired: { state: "connected", generation: 6, failure: null } }),
      retry, list: async () => [{ sessionId: "stable", daemonEpoch: "new" }],
    });
    await recovery.ready;
    expect(retry).not.toHaveBeenCalled();
    expect(dispatch.mock.calls.at(-1)?.[0]).toMatchObject({ status: { state: "connected", generation: 6 } });
    recovery.stop();
  });

  it.each([
    ["restored", "claude"],
    ["interrupted", null],
  ] as const)("moves a pane to the session its target restored (%s)", async (state, agentType) => {
    const dispatch = vi.fn();
    const retry = vi.fn(async () => undefined);
    const recovery = startSshRecovery({ sessions: [session], dispatch, onError: error => { throw error; },
      subscribe: async () => () => {},
      status: async () => ({ type: "remoteSessionDetailsOk", details: null, legacyDirectSsh: false,
        paired: { state: "reconnecting", generation: 0, failure: null, replacement: {
          sessionId: "restored", daemonEpoch: "9", incarnation: "paired:restored",
          continuity: { state, owned: true, recoveredFrom: "target-old" },
        } } }),
      retry, list: async () => [],
    });
    await vi.waitFor(() => expect(dispatch).toHaveBeenCalledOnce());
    const action = dispatch.mock.calls[0][0];
    expect(action).toMatchObject({ type: "REBIND_SESSION_BACKEND", sessionId: "pane", backendSessionId: "restored", daemonEpoch: "9" });
    const layout = createLayoutState();
    const next = workspaceReducer({ worktrees: [], activeWorktreePath: "/srv", layout, sessions: { pane: session } }, action);
    expect(next.sessions.pane).toMatchObject({ backendSessionId: "restored", incarnation: "paired:restored", lifecycle: "running" });
    expect(next.sessions.pane.agentType ?? null).toBe(agentType);
    expect(next.layout).toBe(layout);
    expect(retry).not.toHaveBeenCalled();
    recovery.stop();
  });

  const expired = { state: "expired" as const, generation: 0, failure: { kind: "disconnected" as const, message: "SESSION_NOT_FOUND" } };
  const answer = (paired: object) => ({ type: "remoteSessionDetailsOk" as const, details: null, legacyDirectSsh: false, paired: paired as never });
  const gone = { type: "REMOTE_SESSION_GONE", sessionId: "pane", backendSessionId: "stable", endRecorded: true };

  it.each(["ended", "closed"])("settles a pane its target no longer has as ended (%s)", async endedOnTarget => {
    const dispatch = vi.fn();
    const retry = vi.fn(async () => undefined);
    const recovery = startSshRecovery({ sessions: [session], dispatch, onError: error => { throw error; },
      subscribe: async () => () => {}, status: async () => answer({ ...expired, endedOnTarget, continuity: { state: "none", owned: true, mayReturn: false } }), retry, list: async () => [],
    });
    await vi.waitFor(() => expect(dispatch).toHaveBeenCalledWith(gone));
    const next = workspaceReducer({ worktrees: [], activeWorktreePath: "/srv", layout: createLayoutState(), sessions: { pane: session } },
      dispatch.mock.calls[0][0]);
    expect(next.sessions.pane).toMatchObject({ backendSessionId: "stable", continuity: { owned: true } });
    expect(dispatch.mock.calls.map(call => call[0].type)).toEqual(["REMOTE_SESSION_GONE"]);
    expect(retry).not.toHaveBeenCalled();
    recovery.stop();
  });

  it("waits while the target cannot yet say what it restores, then settles the pane", async () => {
    let emit: (status: any) => void = () => {};
    const dispatch = vi.fn();
    const status = vi.fn()
      .mockResolvedValueOnce(answer({ state: "reconnecting", generation: 0, failure: null }))
      .mockResolvedValue(answer({ ...expired, endedOnTarget: "ended", continuity: { state: "none", owned: true, mayReturn: false } }));
    const recovery = startSshRecovery({ sessions: [session], dispatch, onError: error => { throw error; },
      subscribe: async listener => { emit = listener; return () => {}; }, status, retry: async () => undefined, list: async () => [],
    });
    await vi.waitFor(() => expect(dispatch).toHaveBeenCalled());
    expect(dispatch).not.toHaveBeenCalledWith(gone);
    emit({ ...sshAuthority, sessionId: "stable", ...expired, replayGap: null });
    await vi.waitFor(() => expect(dispatch).toHaveBeenCalledWith(gone));
    recovery.stop();
  });

  describe("a pane another device controls", () => {
    beforeEach(() => { vi.useFakeTimers(); });
    afterEach(() => { vi.useRealTimers(); });

    const heldBy = (holder: string) => ({ state: "disconnected" as const, generation: 0,
      failure: { kind: "disconnected" as const, message: "CONTROL_CONFLICT", holder, takeover: true } });
    const descriptor = { backendSessionId: "stable", hostId: "paired-host", incarnation: "life", daemonEpoch: "7",
      target: { machineId: "m", daemonEpoch: "7", sessionId: "target" } };

    function start(status: (id: string) => Promise<RemoteSessionStatusResponse>, sessions = [session]) {
      const seams = { emit: (_status: object) => {}, panesChanged: (_hostId: string) => {} };
      const dispatch = vi.fn();
      const retry = vi.fn(async () => undefined);
      const recovery = startSshRecovery({ sessions, dispatch, retry, onError: error => { throw error; },
        status, list: async () => [], slowProbeIntervalMs: SSH_PAUSED_PROBE_INTERVAL_MS,
        subscribe: async listener => {
          seams.emit = status => listener({ ...sshAuthority, sessionId: "stable", replayGap: null, descriptor, ...status } as TerminalRemoteStatus);
          return () => {};
        },
        subscribePanesChanged: async listener => { seams.panesChanged = listener; return () => {}; } });
      return { recovery, dispatch, retry, seams };
    }

    it("is never dialed from here, names a new holder, and recovers again once it was taken over", async () => {
      let paired: object = heldBy("Studio");
      const status = vi.fn(async () => answer(paired));
      const { recovery, dispatch, retry, seams } = start(status);
      await recovery.ready;
      const shown = () => dispatch.mock.calls.map(([action]) => action).filter(action => action.type === "SESSION_REMOTE_STATUS").at(-1)?.status;
      expect(shown()).toMatchObject(heldBy("Studio"));

      await vi.advanceTimersByTimeAsync(SSH_PAUSED_PROBE_INTERVAL_MS);
      window.dispatchEvent(new Event("focus"));
      await vi.advanceTimersByTimeAsync(0);
      expect(status).toHaveBeenCalledTimes(3);
      expect(retry).not.toHaveBeenCalled();

      seams.emit(heldBy("Laptop"));
      expect(shown()).toMatchObject(heldBy("Laptop"));
      expect(retry).not.toHaveBeenCalled();

      seams.emit({ state: "connected", generation: 2, failure: null });
      paired = { state: "disconnected", generation: 2, failure: { kind: "transport", message: "link lost" } };
      seams.emit(paired);
      await vi.advanceTimersByTimeAsync(0);
      expect(retry).toHaveBeenCalled();
      recovery.stop();
    });

    it("is checked in one round with the others, whenever each of them was refused", async () => {
      let held = ["pane-0"];
      const status = vi.fn(async (id: string) => answer(held.includes(id) ? heldBy("Studio")
        : { state: "connected", generation: 0, failure: null }));
      const ids = Array.from({ length: 20 }, (_, index) => `pane-${index}`);
      const { recovery, seams } = start(status, ids.map(id => ({ ...session, id, backendSessionId: id })));
      await recovery.ready;
      await vi.advanceTimersByTimeAsync(SSH_PAUSED_PROBE_INTERVAL_MS / 2);
      held = ids;
      for (const sessionId of ids.slice(1)) {
        seams.emit({ sessionId, descriptor: { ...descriptor, backendSessionId: sessionId }, ...heldBy("Studio") });
      }
      await vi.advanceTimersByTimeAsync(0);
      status.mockClear();

      await vi.advanceTimersByTimeAsync(SSH_PAUSED_PROBE_INTERVAL_MS / 2);
      expect(status.mock.calls.map(([id]) => id).sort()).toEqual([...ids].sort());
      recovery.stop();
    });

    it.each([
      ["with a recorded end", { ...expired, failure: { kind: "disconnected", message: "CONTROL_CONFLICT" }, endedOnTarget: "ended",
        continuity: { state: "none", owned: true, mayReturn: false } }],
      ["with a plain exit", { state: "expired", generation: 0, failure: null }],
    ])("is no longer shown as held once the next check finds it over %s", async (_how, after) => {
      let paired: object = heldBy("Studio");
      const { recovery, dispatch, retry } = start(async () => answer(paired));
      await recovery.ready;
      // A refused attach leaves the block on the pane as well.
      const refused = { ...session, recoveryState: { phase: "blocked" as const, reason: "CONTROL_CONFLICT" } };
      const pane = () => dispatch.mock.calls.reduce((state, [action]) => workspaceReducer(state, action), {
        worktrees: [], activeWorktreePath: "/srv", layout: createLayoutState(), sessions: { pane: refused },
      } as WorkspaceState).sessions.pane;
      expect(isOpenElsewhere(pane())).toBe(true);

      paired = after;
      await vi.advanceTimersByTimeAsync(SSH_PAUSED_PROBE_INTERVAL_MS);
      expect(isOpenElsewhere(pane())).toBe(false);
      expect(pane()).toMatchObject({ recoveryState: null, remoteFailure: null });
      expect(retry).not.toHaveBeenCalled();
      recovery.stop();
    });

    it.each([
      ["This terminal could not be started again.", { state: "failed", owned: true, reason: "spawnFailed" }],
      ["The previous process of this terminal is still running.", { state: "interrupted", owned: true, reason: "processSurvived" }],
      ["This terminal could not be restored.", undefined],
    ])("says why its machine could not restore it: %s", async (notice, continuity) => {
      let paired: object = heldBy("Studio");
      const { recovery, dispatch, retry } = start(async () => answer(paired));
      await recovery.ready;
      paired = { ...expired, failure: { kind: "disconnected", message: "CONTROL_CONFLICT" }, continuity };
      await vi.advanceTimersByTimeAsync(SSH_PAUSED_PROBE_INTERVAL_MS);
      const pane = dispatch.mock.calls.reduce((state, [action]) => workspaceReducer(state, action), {
        worktrees: [], activeWorktreePath: "/srv", layout: createLayoutState(), sessions: { pane: session },
      } as WorkspaceState).sessions.pane;
      expect(pane).toMatchObject({ backendSessionId: "stable", lifecycle: "exited", remoteConnectionState: "expired" });
      expect(paneContinuityNotice(pane)).toBe(notice);
      expect(isOpenElsewhere(pane)).toBe(false);
      expect(retry).not.toHaveBeenCalled();
      recovery.stop();
    });

    it.each([
      ["ended", { ...expired, endedOnTarget: "ended", continuity: { state: "none", owned: true, mayReturn: false } }, gone],
      ["was replaced", { state: "reconnecting", generation: 0, failure: null,
        replacement: { sessionId: "restored", daemonEpoch: "9", incarnation: "paired:restored" } },
        { type: "REBIND_SESSION_BACKEND", sessionId: "pane", backendSessionId: "restored" }],
    ])("learns that it %s when its machine announces the change", async (_what, after, expected) => {
      let paired: object = heldBy("Studio");
      const status = vi.fn(async () => answer(paired));
      const { recovery, dispatch, retry, seams } = start(status);
      await recovery.ready;
      seams.emit(heldBy("Studio"));
      const asked = status.mock.calls.length;

      paired = after;
      seams.panesChanged("another-host");
      await vi.advanceTimersByTimeAsync(0);
      expect(status).toHaveBeenCalledTimes(asked);
      seams.panesChanged("paired-host");
      await vi.advanceTimersByTimeAsync(0);

      expect(dispatch).toHaveBeenCalledWith(expect.objectContaining(expected));
      expect(retry).not.toHaveBeenCalled();
      recovery.stop();
    });
  });

  it.each([
    ["was closed", { ...expired, endedOnTarget: "closed" }, gone],
    ["was offered again", { state: "reconnecting", generation: 0, failure: null,
      replacement: { sessionId: "restored", daemonEpoch: "9", incarnation: "paired:restored" } },
      { type: "REBIND_SESSION_BACKEND", sessionId: "pane", backendSessionId: "restored" }],
  ])("shows a pane that crashed on its target as ended at once, and learns later that it %s", async (_what, after, expected) => {
    let paired: object = { ...expired, endedOnTarget: "ended", continuity: { state: "none", owned: true, mayReturn: true } };
    let panesChanged: (hostId: string) => void = () => {};
    const dispatch = vi.fn();
    const retry = vi.fn(async () => undefined);
    const recovery = startSshRecovery({ sessions: [session], dispatch, retry, onError: error => { throw error; },
      status: async () => answer(paired), list: async () => [], subscribe: async () => () => {},
      subscribePanesChanged: async listener => { panesChanged = listener; return () => {}; },
    });
    await recovery.ready;
    const pane = dispatch.mock.calls.reduce((state, [action]) => workspaceReducer(state, action), {
      worktrees: [], activeWorktreePath: "/srv", layout: createLayoutState(), sessions: { pane: session },
    } as WorkspaceState).sessions.pane;
    expect(pane).toMatchObject({ backendSessionId: "stable", lifecycle: "exited", continuity: { reason: "endedByOwner", mayReturn: true } });
    expect(dispatch).not.toHaveBeenCalledWith(gone);

    paired = after;
    panesChanged("paired-host");
    await vi.waitFor(() => expect(dispatch).toHaveBeenCalledWith(expect.objectContaining(expected)));
    expect(retry).not.toHaveBeenCalled();
    recovery.stop();
  });

  it("leaves a pane of a target that does not restore panes to the client", async () => {
    const dispatch = vi.fn();
    let emit: (status: any) => void = () => {};
    const lost = { state: "expired" as const, generation: 0, failure: { kind: "expired" as const, message: "SESSION_NOT_FOUND" } };
    const recovery = startSshRecovery({ sessions: [session], dispatch, onError: error => { throw error; },
      subscribe: async listener => { emit = listener; return () => {}; }, status: async () => answer(lost), list: async () => [],
      retry: async () => undefined,
    });
    await vi.waitFor(() => expect(dispatch).toHaveBeenCalled());
    emit({ ...sshAuthority, sessionId: "stable", ...lost, replayGap: null });
    await vi.waitFor(() => expect(dispatch).toHaveBeenCalledWith(expect.objectContaining({ type: "SESSION_REMOTE_STATUS",
      status: expect.objectContaining({ state: "expired" }) })));
    expect(dispatch).not.toHaveBeenCalledWith(expect.objectContaining({ type: "REMOTE_SESSION_GONE" }));
    recovery.stop();
  });

  it("keeps a pane reconnecting while its target is restoring or unreachable", async () => {
    const dispatch = vi.fn();
    const recovery = startSshRecovery({ sessions: [session], dispatch, onError: error => { throw error; },
      subscribe: async () => () => {},
      status: async () => ({ type: "remoteSessionDetailsOk", details: null, legacyDirectSsh: false,
        paired: { state: "reconnecting", generation: 0, failure: null } }),
      list: async () => [],
    });
    await recovery.ready;
    const next = workspaceReducer({ worktrees: [], activeWorktreePath: "/srv", layout: createLayoutState(), sessions: { pane: session } },
      dispatch.mock.calls.at(-1)![0]);
    expect(next.sessions.pane).toMatchObject({ backendSessionId: "stable", lifecycle: "running", remoteConnectionState: "reconnecting" });
    recovery.stop();
  });

  it("does not resume a pane a restoring target ended", () => {
    const state: WorkspaceState = { worktrees: [], activeWorktreePath: "/srv", layout: createLayoutState(), sessions: { pane: session } };
    const next = workspaceReducer(state, { type: "SESSION_REMOTE_STATUS", status: { ...sshAuthority, sessionId: "stable",
      state: "expired", generation: 0, failure: { kind: "disconnected", message: "SESSION_NOT_FOUND" }, replayGap: null } });
    expect(next.sessions.pane).toMatchObject({ backendSessionId: "stable", remoteConnectionState: "expired" });
  });

  it("re-arms a pane whose proxy is not running and settles on the recovered proxy", async () => {
    const dispatch = vi.fn();
    const retry = vi.fn(async () => undefined);
    const status = vi.fn()
      .mockResolvedValueOnce({ type: "remoteSessionDetailsOk", details: null, legacyDirectSsh: false,
        paired: { state: "disconnected", generation: 0, failure: { kind: "disconnected", message: "OWNER_UNAVAILABLE" } } })
      .mockResolvedValueOnce({ type: "remoteSessionDetailsOk", details: null, legacyDirectSsh: false,
        paired: { state: "connected", generation: 6, failure: null } });
    const recovery = startSshRecovery({ sessions: [session], dispatch, onError: error => { throw error; },
      subscribe: async () => () => {}, status, retry,
      list: async () => [{ sessionId: "stable", daemonEpoch: "new" }],
    });
    await recovery.ready;
    expect(retry).toHaveBeenCalledOnce();
    expect(dispatch.mock.calls.at(-1)?.[0]).toMatchObject({ status: { state: "connected", generation: 6 } });
    recovery.stop();
  });

  it("publishes a proxy drop that carries no controller generation", async () => {
    let emit: (status: TerminalRemoteStatus) => Promise<void> | void = () => {};
    const dispatch = vi.fn();
    const recovery = startSshRecovery({ sessions: [session], dispatch, onError: error => { throw error; },
      subscribe: async handler => { emit = handler; return () => {}; },
      status: async () => ({ type: "remoteSessionDetailsOk", details: null, legacyDirectSsh: false,
        paired: { state: "connected", generation: 6, failure: null } }),
      list: async () => [{ sessionId: "stable", daemonEpoch: "new" }],
    });
    await recovery.ready;
    dispatch.mockClear();
    void emit({ ...sshAuthority, sessionId: "stable", state: "reconnecting", generation: 0, failure: null, replayGap: null,
      descriptor: { backendSessionId: "stable", hostId: "h", incarnation: "inc", daemonEpoch: "7",
        target: { machineId: "m", daemonEpoch: "7", sessionId: "s" } } });
    expect(dispatch.mock.calls[0]?.[0]).toMatchObject({ status: { state: "reconnecting" } });
    recovery.stop();
  });

  const parkedDetails = (state: RemoteConnectionState, generation: number, failure: any = null): RemoteSessionStatusResponse => ({
    type: "remoteSessionDetailsOk" as const, legacyDirectSsh: false,
    details: { ...sshAuthority, state, generation, failure: failure ?? (state === "disconnected" ? { kind: "transport", message: "SSH setup error" } : null),
      replayGap: null, attempts: state === "disconnected" ? 5 : 0, pid: 10,
      descriptor: { backendSessionId: "stable", target: { hostId: "h", ownerId: "o", backendSessionId: "remote", epoch: "1" },
        config: {}, clientRequestId: "request", remoteCursor: "0", cols: 80, rows: 24 } },
  } satisfies RemoteSessionStatusResponse);

  it("re-arms a transport the daemon parked in disconnected and settles on the recovered status", async () => {
    const dispatch = vi.fn();
    const retry = vi.fn(async () => ({ type: "retryRemoteSessionOk" as const }));
    const status = vi.fn()
      .mockResolvedValueOnce(parkedDetails("disconnected", 257))
      .mockResolvedValueOnce(parkedDetails("connected", 258));
    const recovery = startSshRecovery({ sessions: [session], dispatch, onError: error => { throw error; },
      subscribe: async () => () => {}, status: status as any, retry,
      list: async () => [{ sessionId: "stable", daemonEpoch: "new" }],
    });
    await recovery.ready;
    expect(retry).toHaveBeenCalledWith("stable");
    expect(dispatch.mock.calls.at(-1)?.[0]).toMatchObject({ type: "SESSION_REMOTE_STATUS", daemonEpoch: "new",
      status: { sessionId: "stable", state: "connected", generation: 258 } });
    recovery.stop();
  });

  function createMockSeams(overrides?: {
    status?: (id: string) => Promise<any>;
    onError?: (err: any) => void;
  }) {
    type Listener<T> = {
      predicate: (val: T) => boolean;
      resolve: (val: T) => void;
      reject: (err: any) => void;
      timer: ReturnType<typeof setTimeout>;
    };
    const dispatchListeners: Listener<any>[] = [];
    const errorListeners: Listener<any>[] = [];

    const notify = <T>(listeners: Listener<T>[], val: T) => {
      for (let i = listeners.length - 1; i >= 0; i--) {
        const l = listeners[i];
        try {
          if (l.predicate(val)) {
            clearTimeout(l.timer);
            listeners.splice(i, 1);
            l.resolve(val);
          }
        } catch (err) {
          clearTimeout(l.timer);
          listeners.splice(i, 1);
          l.reject(err);
        }
      }
    };

    const addWaiter = <T>(listeners: Listener<T>[], predicate: (val: T) => boolean, timeoutMs = 2000, desc = "event"): Promise<T> => {
      return new Promise<T>((resolve, reject) => {
        const timer = setTimeout(() => {
          const idx = listeners.findIndex(l => l.timer === timer);
          if (idx !== -1) listeners.splice(idx, 1);
          reject(new Error(`Timed out after ${timeoutMs}ms waiting for ${desc}`));
        }, timeoutMs);
        listeners.push({ predicate, resolve, reject, timer });
      });
    };

    const dispatch = vi.fn((action: any) => {
      notify(dispatchListeners, action);
    });

    const onError = vi.fn((err: any) => {
      notify(errorListeners, err);
      overrides?.onError?.(err);
    });

    const list = vi.fn(async () => {
      return [{ sessionId: "stable", daemonEpoch: "new" }];
    });

    const status = vi.fn(async (id: string) => {
      const res = overrides?.status ? await overrides.status(id) : parkedDetails("disconnected", 400);
      return res;
    });

    return {
      dispatch,
      onError,
      list,
      status,
      waitForSettled: (generation: number, timeoutMs?: number) =>
        addWaiter(dispatchListeners, a => a?.daemonEpoch === "new" && a?.status?.generation === generation, timeoutMs, `settled status gen ${generation}`),
      waitForError: (predicate: (err: any) => boolean = () => true, timeoutMs?: number) =>
        addWaiter(errorListeners, predicate, timeoutMs, "onError"),
    };
  }

  const park: TerminalRemoteStatus = {
    ...sshAuthority,
    sessionId: "stable",
    state: "disconnected",
    generation: 5,
    failure: null,
    replayGap: null,
  };

  it("re-arms on each new park and ignores repeats of the same one", async () => {
    let emit!: (status: TerminalRemoteStatus) => Promise<void>;
    let currentProbeGen = 5;
    const seams = createMockSeams({
      onError: error => { throw error; },
      status: async () => parkedDetails("disconnected", currentProbeGen),
    });
    const retryListeners: Array<() => void> = [];
    const retry = vi.fn(async () => {
      const res = { type: "retryRemoteSessionOk" as const };
      for (const l of [...retryListeners]) l();
      return res;
    });
    const waitForRetryCount = (target: number, timeoutMs = 2000) => {
      if (retry.mock.calls.length >= target) return Promise.resolve();
      return new Promise<void>((resolve, reject) => {
        const timer = setTimeout(() => reject(new Error(`Timed out waiting for retry count ${target}`)), timeoutMs);
        const check = () => {
          if (retry.mock.calls.length >= target) {
            clearTimeout(timer);
            const idx = retryListeners.indexOf(check);
            if (idx !== -1) retryListeners.splice(idx, 1);
            resolve();
          }
        };
        retryListeners.push(check);
      });
    };

    const recovery = startSshRecovery({
      sessions: [session],
      dispatch: seams.dispatch,
      onError: seams.onError,
      subscribe: async handler => {
        emit = handler as (status: TerminalRemoteStatus) => Promise<void>;
        return () => {};
      },
      status: seams.status,
      retry,
      list: seams.list,
    });
    await recovery.subscribed;

    // 1. First park at generation 5 triggers retry 1:
    currentProbeGen = 5;
    const waitRetry1 = waitForRetryCount(1);
    const waitPark = seams.waitForSettled(5);
    await emit({ ...sshAuthority, sessionId: "stable", state: "disconnected", generation: 5, failure: null, replayGap: null });
    await waitPark;
    await waitRetry1;
    expect(retry).toHaveBeenCalledTimes(1);

    // 2. Repeat of same park at generation 5 is ignored (zero extra retry):
    const waitRepeat = seams.waitForSettled(5);
    await emit({ ...sshAuthority, sessionId: "stable", state: "disconnected", generation: 5, failure: null, replayGap: null });
    await waitRepeat;
    expect(retry).toHaveBeenCalledTimes(1);

    // 3. Reconnect at generation 6:
    currentProbeGen = 6;
    const waitReconnect = seams.waitForSettled(6);
    await emit({ ...sshAuthority, sessionId: "stable", state: "reconnecting", generation: 6, failure: null, replayGap: null });
    await waitReconnect;

    // 4. New park at generation 7 triggers retry 2:
    currentProbeGen = 7;
    const waitRetry2 = waitForRetryCount(2);
    const waitPark2 = seams.waitForSettled(7);
    await emit({ ...sshAuthority, sessionId: "stable", state: "disconnected", generation: 7, failure: null, replayGap: null });
    await waitPark2;
    await waitRetry2;
    expect(retry).toHaveBeenCalledTimes(2);

    recovery.stop();
  });

  it("supports recovery attempts over 10 failures with bounded backoff", async () => {
    let emit: (status: TerminalRemoteStatus) => void = () => {};
    const identityKey = JSON.stringify(["ssh", "pane", "stable", null]);
    type SettledAttempt = Parameters<NonNullable<Parameters<typeof startSshRecovery>[0]["onAttemptSettled"]>>[0];
    type Outcome = RecoveryOutcome & { readonly backendSessionId?: string };
    const waiterTimers = new Set<ReturnType<typeof setTimeout>>();
    const observations = <T,>() => {
      const listeners = new Set<(value: T) => void>();
      return {
        publish: (value: T) => {
          for (const listener of [...listeners]) listener(value);
        },
        next: (predicate: (value: T) => boolean) => new Promise<T>((resolve, reject) => {
          const timer = setTimeout(() => {
            listeners.delete(listener);
            waiterTimers.delete(timer);
            reject(new Error("Timed out waiting for SSH recovery observation"));
          }, 2000);
          const listener = (value: T) => {
            if (!predicate(value)) return;
            clearTimeout(timer);
            waiterTimers.delete(timer);
            listeners.delete(listener);
            resolve(value);
          };
          waiterTimers.add(timer);
          listeners.add(listener);
        }),
      };
    };
    const outcomes = observations<Outcome>();
    const settlements = observations<SettledAttempt>();
    let virtualTime = 1000;
    type TimerRecord = { id: number; cb: () => void; due: number; delay: number };
    const timers = new Map<number, TimerRecord>();
    const scheduled = observations<TimerRecord>();
    let timerIdSeq = 0;
    const virtualClock = {
      now: () => virtualTime,
      setTimeout: (cb: () => void, ms: number) => {
        const id = ++timerIdSeq;
        const timer = { id, cb, due: virtualTime + ms, delay: ms };
        timers.set(id, timer);
        scheduled.publish(timer);
        return id;
      },
      clearTimeout: (id: unknown) => {
        if (typeof id === "number") timers.delete(id);
      },
    };
    // Given: every completed retry fails; the eventual retry remains held across ready.
    let releaseRetry: (value: unknown) => void = () => {};
    const heldRetry = new Promise<unknown>(resolve => { releaseRetry = resolve; });
    const retryEntries = observations<number>();
    let retryCount = 0;
    const retry = vi.fn(async (_id: string) => {
      retryEntries.publish(++retryCount);
      if (retryCount === SSH_AUTO_RETRY_LIMIT) return heldRetry;
      throw { code: "IO_ERROR", message: "SSH transport unavailable", details: { kind: "transport" } };
    });
    const seams = createMockSeams({
      onError: error => { throw error; },
      status: async () => parkedDetails("disconnected", 100),
    });
    const nextFailure = (attempt: number) => ({
      settled: settlements.next(value => value.backendSessionId === "stable" &&
        value.identityKey === identityKey && value.attemptNumber === attempt),
      outcome: outcomes.next(value => value.backendSessionId === "stable" &&
        value.identityKey === identityKey && value.phase === "retryable" && value.attempt === attempt),
      backoff: scheduled.next(value => value.delay === Math.min(250 * 2 ** (attempt - 1), 4000)),
    });
    let failure = nextFailure(1);
    const recovery = startSshRecovery({
      sessions: [session],
      dispatch: seams.dispatch,
      onError: seams.onError,
      subscribe: async handler => {
        emit = handler;
        return () => {};
      },
      status: seams.status,
      retry,
      list: seams.list,
      clock: virtualClock,
      initialDelayMs: 250,
      maxDelayMs: 4000,
      backoffFactor: 2,
      onOutcome: outcomes.publish,
      onAttemptSettled: settlements.publish,
    });
    try {
      await recovery.subscribed;
      let backoff: TimerRecord | undefined;
      // The flight that reaches SSH_AUTO_RETRY_LIMIT is held, so automatic recovery never pauses here.
      for (let attempt = 1; attempt < SSH_AUTO_RETRY_LIMIT; attempt++) {
        const settled = await failure.settled;
        const outcome = await failure.outcome;
        expect(outcome).toMatchObject({ phase: "retryable", reason: "transport", token: settled.token });
        backoff = await failure.backoff;
        expect(retry).toHaveBeenCalledTimes(attempt);
        expect(seams.status).toHaveBeenCalledTimes(attempt * 2);
        expect(timers.size).toBe(1);
        if (attempt < SSH_AUTO_RETRY_LIMIT - 1) {
          failure = nextFailure(attempt + 1);
          timers.delete(backoff.id);
          virtualTime = backoff.due;
          backoff.cb();
        }
      }
      expect(backoff).toBeDefined();
      if (!backoff) throw new Error(`Missing recovery backoff after ${SSH_AUTO_RETRY_LIMIT - 1} failed attempts`);

      // When: hold the next flight, then deliver authoritative connected for the same owner.
      const entered = retryEntries.next(count => count === SSH_AUTO_RETRY_LIMIT);
      const settled = settlements.next(value => value.backendSessionId === "stable" &&
        value.identityKey === identityKey && value.attemptNumber === SSH_AUTO_RETRY_LIMIT);
      timers.delete(backoff.id);
      virtualTime = backoff.due;
      backoff.cb();
      await entered;
      expect(retry).toHaveBeenCalledTimes(SSH_AUTO_RETRY_LIMIT);
      expect(seams.status).toHaveBeenCalledTimes(SSH_AUTO_RETRY_LIMIT * 2 - 1);
      const ready = outcomes.next(value => value.backendSessionId === "stable" &&
        value.identityKey === identityKey && value.phase === "ready");
      const connected = seams.waitForSettled(101);
      emit({ ...sshAuthority, sessionId: "stable", state: "connected", generation: 101, failure: null, replayGap: null });
      const readyOutcome = await ready;
      await connected;
      expect(seams.dispatch.mock.calls.at(-1)?.[0]).toMatchObject({
        daemonEpoch: "new", status: { sessionId: "stable", state: "connected", generation: 101 },
      });

      // Then: late completion cannot create another flight, probe, or backoff after ready.
      releaseRetry({ type: "retryRemoteSessionOk" });
      const lateAttempt = await settled;
      expect(lateAttempt.token).toBe(SSH_AUTO_RETRY_LIMIT);
      expect(readyOutcome.token).toBe(SSH_AUTO_RETRY_LIMIT + 1);
      expect(lateAttempt.token).toBeLessThan(readyOutcome.token);
      expect(retry).toHaveBeenCalledTimes(SSH_AUTO_RETRY_LIMIT);
      expect(retry.mock.calls.every(([id]) => id === "stable")).toBe(true);
      expect(seams.status).toHaveBeenCalledTimes(SSH_AUTO_RETRY_LIMIT * 2 - 1);
      expect(timers.size).toBe(0);
      expect(seams.onError).not.toHaveBeenCalled();
    } finally {
      recovery.stop();
      releaseRetry({ type: "retryRemoteSessionOk" });
      for (const timer of waiterTimers) clearTimeout(timer);
    }
  });

  it("coalesces burst disconnected events into a single recovery flight", async () => {
    let emit: (status: any) => void = () => {};
    let resolveProbe!: (value: any) => void;
    const probePromise = new Promise(resolve => { resolveProbe = resolve; });
    const retry = vi.fn(async () => ({ type: "retryRemoteSessionOk" as const }));
    const status = vi.fn().mockReturnValue(probePromise);
    const seams = createMockSeams({
      status: status as any,
      onError: error => { throw error; },
    });
    const recovery = startSshRecovery({
      sessions: [session],
      dispatch: seams.dispatch,
      onError: seams.onError,
      subscribe: async handler => { emit = handler; return () => {}; },
      status: seams.status as any,
      retry,
      list: seams.list,
    });
    await recovery.subscribed;
    emit({ ...park, generation: 10 });
    emit({ ...park, generation: 11 });
    emit({ ...park, generation: 12 });
    emit({ ...park, generation: 13 });
    resolveProbe(parkedDetails("disconnected", 400));
    const waitSettled = seams.waitForSettled(400);
    await waitSettled;
    expect(retry).toHaveBeenCalledTimes(1);
    recovery.stop();
  });

  it("releases single-flight owner when attempt deadline is exceeded", async () => {
    let emit!: (status: TerminalRemoteStatus) => void;
    let resolveRetry!: (value: any) => void;
    const retryPromise = new Promise(resolve => { resolveRetry = resolve; });
    let retryCalledResolve!: () => void;
    let retryTimeout: ReturnType<typeof setTimeout> | undefined;
    const retryCalledPromise = new Promise<void>((resolve, reject) => {
      retryTimeout = setTimeout(() => reject(new Error("Timed out waiting for retry entry")), 2000);
      retryCalledResolve = () => {
        clearTimeout(retryTimeout);
        resolve();
      };
    });
    retryCalledPromise.catch(() => {});
    const retry = vi.fn(() => {
      retryCalledResolve();
      return retryPromise;
    });

    let probeCount = 0;
    let probe2Resolve!: () => void;
    let probe2Timeout: ReturnType<typeof setTimeout> | undefined;
    const probe2CalledPromise = new Promise<void>((resolve, reject) => {
      probe2Timeout = setTimeout(() => reject(new Error("Timed out waiting for probe 2 entry")), 2000);
      probe2Resolve = () => {
        clearTimeout(probe2Timeout);
        resolve();
      };
    });
    probe2CalledPromise.catch(() => {});

    let resolveProbe2!: (value: any) => void;
    const probe2Promise = new Promise(resolve => { resolveProbe2 = resolve; });

    const status = vi.fn(async () => {
      probeCount++;
      if (probeCount === 1) {
        return parkedDetails("disconnected", 400);
      }
      probe2Resolve();
      return probe2Promise;
    });

    let timerIdSeq = 0;
    type TimerRecord = { id: number; cb: () => void; due: number; delayMs: number };
    const timerMap = new Map<number, TimerRecord>();
    const timerWaiters: Array<(rec: TimerRecord) => void> = [];

    const mockClock = {
      now: () => 1000,
      setTimeout: (cb: () => void, delayMs: number) => {
        const id = ++timerIdSeq;
        const rec: TimerRecord = { id, cb, due: 1000 + delayMs, delayMs };
        timerMap.set(id, rec);
        for (const waiter of [...timerWaiters]) {
          waiter(rec);
        }
        return id;
      },
      clearTimeout: (id: number) => {
        timerMap.delete(id);
      },
      waitForTimer: (predicate: (t: TimerRecord) => boolean, timeoutMs = 2000, desc = "timer") => {
        for (const t of timerMap.values()) {
          if (predicate(t)) return Promise.resolve(t);
        }
        return new Promise<TimerRecord>((resolve, reject) => {
          const timeoutHandle = setTimeout(() => {
            const idx = timerWaiters.indexOf(waiter);
            if (idx !== -1) timerWaiters.splice(idx, 1);
            reject(new Error(`Timed out after ${timeoutMs}ms waiting for ${desc}`));
          }, timeoutMs);
          const waiter = (t: TimerRecord) => {
            if (predicate(t)) {
              clearTimeout(timeoutHandle);
              const idx = timerWaiters.indexOf(waiter);
              if (idx !== -1) timerWaiters.splice(idx, 1);
              resolve(t);
            }
          };
          timerWaiters.push(waiter);
        });
      },
    };

    const seams = createMockSeams();

    type SettledAttempt = Parameters<NonNullable<Parameters<typeof startSshRecovery>[0]["onAttemptSettled"]>>[0];
    let resolveSettled!: (attempt: SettledAttempt) => void;
    let settledTimeout: ReturnType<typeof setTimeout> | undefined;
    const oldAttemptSettled = new Promise<SettledAttempt>((resolve, reject) => {
      settledTimeout = setTimeout(() => reject(new Error("Timed out waiting for attempt 1 settlement")), 2000);
      resolveSettled = attempt => {
        clearTimeout(settledTimeout);
        resolve(attempt);
      };
    });
    oldAttemptSettled.catch(() => {});

    let resolveSettled2!: (attempt: SettledAttempt) => void;
    let settled2Timeout: ReturnType<typeof setTimeout> | undefined;
    const attempt2Settled = new Promise<SettledAttempt>((resolve, reject) => {
      settled2Timeout = setTimeout(() => reject(new Error("Timed out waiting for attempt 2 settlement")), 2000);
      resolveSettled2 = attempt => {
        clearTimeout(settled2Timeout);
        resolve(attempt);
      };
    });
    attempt2Settled.catch(() => {});

    const publishedOutcomes: any[] = [];
    let resolveTimeoutOutcome!: (outcome: any) => void;
    let outcomeTimeout: ReturnType<typeof setTimeout> | undefined;
    const timeoutOutcomePromise = new Promise<any>((resolve, reject) => {
      outcomeTimeout = setTimeout(() => reject(new Error("Timed out waiting for timeout outcome")), 2000);
      resolveTimeoutOutcome = outcome => {
        clearTimeout(outcomeTimeout);
        resolve(outcome);
      };
    });
    timeoutOutcomePromise.catch(() => {});

    let resolveAttempt2Outcome!: (outcome: RecoveryOutcome) => void;
    let attempt2OutcomeTimeout: ReturnType<typeof setTimeout> | undefined;
    const attempt2OutcomePromise = new Promise<RecoveryOutcome>((resolve, reject) => {
      attempt2OutcomeTimeout = setTimeout(() => reject(new Error("Timed out waiting for attempt 2 outcome")), 2000);
      resolveAttempt2Outcome = outcome => {
        clearTimeout(attempt2OutcomeTimeout);
        resolve(outcome);
      };
    });
    attempt2OutcomePromise.catch(() => {});

    const expectedIdentityKey = JSON.stringify(["ssh", "pane", "stable", null]);

    // Pre-arm readyPromise
    const recovery = startSshRecovery({
      sessions: [session],
      dispatch: seams.dispatch,
      onError: seams.onError,
      subscribe: async handler => { emit = handler; return () => {}; },
      status: status as any,
      retry,
      list: seams.list,
      clock: mockClock as any,
      attemptDeadlineMs: 100,
      onOutcome: outcome => {
        publishedOutcomes.push(outcome);
        if (outcome.phase === "retryable" && outcome.reason === "timeout") {
          resolveTimeoutOutcome(outcome);
        } else if (outcome.phase === "retryable" && outcome.attempt === 2) {
          resolveAttempt2Outcome(outcome);
        }
      },
      onAttemptSettled: attempt => {
        if (attempt.attemptNumber === 1) {
          resolveSettled(attempt);
        } else if (attempt.attemptNumber === 2) {
          resolveSettled2(attempt);
        }
      },
    });
    try {
      await recovery.subscribed;
      expect(emit).toBeDefined();

      // 1. Await entry into retry for attempt 1
      await retryCalledPromise;
      expect(retry).toHaveBeenCalledTimes(1);

      // 2. Owning attempt deadline timer (100ms) selected after retry entry
      const deadlineTimer = await mockClock.waitForTimer(t => t.delayMs === 100, 2000, "deadline timer");
      timerMap.delete(deadlineTimer.id);
      deadlineTimer.cb();

      // 3. Observable timeout publication published before old retry resolved
      const timeoutOutcome = await timeoutOutcomePromise;
      expect(timeoutOutcome).toMatchObject({
        phase: "retryable",
        reason: "timeout",
        attempt: 1,
      });

      // 4. Backoff timer for attempt 2 (delayMs: 250) scheduled in clock queue (single-flight owner slot freed)
      const nextAttemptTimer = await mockClock.waitForTimer(t => t.delayMs === 250, 2000, "attempt 2 backoff timer");
      expect(nextAttemptTimer).toBeDefined();

      // 5. Fire attempt 2 backoff timer while old attempt 1 retry is STILL held
      timerMap.delete(nextAttemptTimer.id);
      nextAttemptTimer.cb();

      // 6. PROVE SECOND PROBE ENTRY while old retry is held:
      await probe2CalledPromise;
      expect(status).toHaveBeenCalledTimes(2);

      // 7. EXERCISE SAME-GENERATION GUARD while old retry is STILL HELD:
      // Probe 2 returns disconnected 400; because old retry is still pending, generation 400
      // is recorded in pendingMutationGenerations. The scheduler suppresses redundant retry
      // and returns retryable boundedly without awaiting the uncertain mutation.
      resolveProbe2(parkedDetails("disconnected", 400));

      // Await attempt 2 settlement and verify retry count stays strictly at 1
      const settled2 = await attempt2Settled;
      expect(settled2.attemptNumber).toBe(2);
      await attempt2OutcomePromise;
      clearTimeout(attempt2OutcomeTimeout);
      expect(retry).toHaveBeenCalledTimes(1);

      // Snapshot outcomes and dispatch before old retry resolves
      const outcomeCountBeforeOldResolve = publishedOutcomes.length;
      const outcomesSnapshot = [...publishedOutcomes];
      const dispatchCallsBeforeOldResolve = seams.dispatch.mock.calls.length;

      // 8. STALE COMPLETION SUPPRESSION: Now resolve attempt 1 retry
      resolveRetry({ type: "retryRemoteSessionOk" });

      // Old attempt settles via onAttemptSettled with exact token and identity match
      const settled1 = await oldAttemptSettled;
      expect(settled1.token).toBe(1);
      expect(settled1.identityKey).toBe(expectedIdentityKey);
      expect(settled1.attemptNumber).toBe(1);

      // Assert dispatch and published outcomes remain strictly invariant across late attempt 1 resolution
      expect(seams.dispatch.mock.calls.length).toBe(dispatchCallsBeforeOldResolve);
      expect(publishedOutcomes.length).toBe(outcomeCountBeforeOldResolve);
      expect(publishedOutcomes).toEqual(outcomesSnapshot);

      await recovery.ready;
    } finally {
      clearTimeout(retryTimeout);
      clearTimeout(probe2Timeout);
      clearTimeout(settledTimeout);
      clearTimeout(settled2Timeout);
      clearTimeout(outcomeTimeout);
      clearTimeout(attempt2OutcomeTimeout);
      try { resolveRetry({ type: "retryRemoteSessionOk" }); } catch {}
      try { resolveProbe2(parkedDetails("connected", 400)); } catch {}
      timerWaiters.length = 0;
      recovery.stop();
    }
  });

  it("does not allow cancelled old recovery flight to apply state after stop", async () => {
    // Given: the first session attempt is held inside its retry producer.
    let resolveRetry: (value: unknown) => void = () => {};
    const retryPromise = new Promise<unknown>(resolve => { resolveRetry = resolve; });
    let retryCalledResolve!: () => void;
    const retryCalledPromise = new Promise<void>(r => { retryCalledResolve = r; });
    const retry = vi.fn(() => {
      retryCalledResolve();
      return retryPromise;
    });

    const status = vi.fn(async () => parkedDetails("disconnected", 400));
    const seams = createMockSeams({
      status,
    });

    // Pre-arm only the exact old attempt; producer resolution is not consumer settlement.
    const oldIdentityKey = JSON.stringify(["ssh", "pane", "stable", null]);
    type SettledAttempt = Parameters<NonNullable<Parameters<typeof startSshRecovery>[0]["onAttemptSettled"]>>[0];
    let observeSettled: (attempt: SettledAttempt) => void = () => {};
    let settledTimeout: ReturnType<typeof setTimeout> | undefined;
    const oldAttemptSettled = new Promise<SettledAttempt>((resolve, reject) => {
      settledTimeout = setTimeout(() => reject(new Error("Timed out waiting for cancelled SSH attempt settlement")), 2000);
      observeSettled = attempt => {
        if (attempt.backendSessionId === "stable" && attempt.token === 1 &&
            attempt.identityKey === oldIdentityKey && attempt.attemptNumber === 1) {
          clearTimeout(settledTimeout);
          resolve(attempt);
        }
      };
    });

    const recovery = startSshRecovery({
      sessions: [session],
      dispatch: seams.dispatch,
      onError: seams.onError,
      subscribe: async () => () => {},
      status: seams.status,
      retry,
      list: seams.list,
      onAttemptSettled: observeSettled,
    });
    try {
      await recovery.subscribed;
      await retryCalledPromise;
      expect(retry).toHaveBeenCalledTimes(1);

      // When: stop the owner before releasing its pending producer.
      recovery.stop();
      const callsBeforeResolve = seams.dispatch.mock.calls.length;
      resolveRetry({ type: "retryRemoteSessionOk" });
      await oldAttemptSettled;

      // Then: the real old continuation finished without a second probe or stale dispatch.
      expect(status).toHaveBeenCalledTimes(1);
      expect(seams.dispatch.mock.calls.length).toBe(callsBeforeResolve);
      expect(seams.dispatch).not.toHaveBeenCalled();
    } finally {
      clearTimeout(settledTimeout);
      recovery.stop();
    }
  });

  it("treats expired target as terminal and does not retry", async () => {
    let emit!: (status: TerminalRemoteStatus) => Promise<void>;
    const retry = vi.fn(async () => ({ type: "retryRemoteSessionOk" as const }));
    let currentProbedState: RemoteConnectionState = "connected";
    let currentProbedGen = 89;
    const seams = createMockSeams({
      status: async () => parkedDetails(currentProbedState, currentProbedGen),
    });
    let exitOutcome: any;
    const recovery = startSshRecovery({
      sessions: [session],
      dispatch: seams.dispatch,
      onError: seams.onError,
      subscribe: async handler => {
        emit = handler as (status: TerminalRemoteStatus) => Promise<void>;
        return () => {};
      },
      status: seams.status as any,
      retry,
      list: seams.list,
      onOutcome: outcome => {
        if (outcome.phase === "exited") {
          exitOutcome = outcome;
        }
      },
    });
    await recovery.subscribed;
    await recovery.ready;

    // Genuine expired event arrives at generation 90:
    currentProbedState = "expired";
    currentProbedGen = 90;
    const waitExpired = seams.waitForSettled(90);
    await emit({ ...sshAuthority, sessionId: "stable", state: "expired", generation: 90, failure: null, replayGap: null });
    await waitExpired;
    expect(exitOutcome).toMatchObject({ phase: "exited" });
    expect(retry).not.toHaveBeenCalled();

    await emit({ ...sshAuthority, sessionId: "stable", state: "disconnected", generation: 91, failure: null, replayGap: null });
    expect(retry).not.toHaveBeenCalled();
    recovery.stop();
  });

  it("rejects stale expired event after newer connected generation and retains genuine exit", async () => {
    let emit!: (status: TerminalRemoteStatus) => Promise<void>;
    const retry = vi.fn(async () => ({ type: "retryRemoteSessionOk" as const }));
    let currentProbedState: RemoteConnectionState = "connected";
    let currentProbedGen = 100;
    const seams = createMockSeams({
      status: async () => parkedDetails(currentProbedState, currentProbedGen),
    });

    let exitOutcome: any;
    const recovery = startSshRecovery({
      sessions: [session],
      dispatch: seams.dispatch,
      onError: seams.onError,
      subscribe: async handler => {
        emit = handler as (status: TerminalRemoteStatus) => Promise<void>;
        return () => {};
      },
      status: seams.status as any,
      retry,
      list: seams.list,
      onOutcome: outcome => {
        if (outcome.phase === "exited") {
          exitOutcome = outcome;
        }
      },
    });
    await recovery.subscribed;

    // 1. Establish initial connected state at generation 100
    const waitConnected = seams.waitForSettled(100);
    await emit({ ...sshAuthority, sessionId: "stable", state: "connected", generation: 100, failure: null, replayGap: null });
    await waitConnected;

    // 2. Stale stream expired event arrives with older generation 99:
    // Stale generation must be rejected BEFORE publication (no exit, no fence)
    await emit({ ...sshAuthority, sessionId: "stable", state: "expired", generation: 99, failure: null, replayGap: null });
    expect(exitOutcome).toBeUndefined();

    // 3. Stale stream connected event arrives with older generation 98:
    // Stale generation must be rejected BEFORE publication
    await emit({ ...sshAuthority, sessionId: "stable", state: "connected", generation: 98, failure: null, replayGap: null });
    expect(exitOutcome).toBeUndefined();

    // 4. Ambiguous expired event arrives at generation 101, but probe reveals target is NOT exited:
    currentProbedState = "connected";
    currentProbedGen = 101;
    await emit({ ...sshAuthority, sessionId: "stable", state: "expired", generation: 101, failure: null, replayGap: null });
    // Describe owner authority is checked; target is connected so terminal fence is NOT applied
    expect(exitOutcome).toBeUndefined();

    // 5. Genuine expired event arrives at generation 102; probe confirms affirmative target exit:
    currentProbedState = "expired";
    currentProbedGen = 102;
    const waitExpired = seams.waitForSettled(102);
    await emit({ ...sshAuthority, sessionId: "stable", state: "expired", generation: 102, failure: null, replayGap: null });
    await waitExpired;
    expect(exitOutcome).toMatchObject({ phase: "exited" });

    recovery.stop();
  });

  it("revalidates held ambiguous expired probe as connected, then allows subsequent genuine exit to fence and report exit", async () => {
    let emit!: (status: TerminalRemoteStatus) => Promise<void>;
    const retry = vi.fn(async () => ({ type: "retryRemoteSessionOk" as const }));
    let resolveProbe101!: (res: RemoteSessionStatusResponse) => void;
    let probe101Timeout: ReturnType<typeof setTimeout> | undefined;
    const probe101Promise = new Promise<RemoteSessionStatusResponse>((resolve, reject) => {
      probe101Timeout = setTimeout(() => reject(new Error("Timed out waiting for probe 101")), 2000);
      resolveProbe101 = res => {
        clearTimeout(probe101Timeout);
        resolve(res);
      };
    });
    probe101Promise.catch(() => {});

    let currentProbeGen = 100;
    const seams = createMockSeams({
      status: async () => {
        if (currentProbeGen === 101) {
          return probe101Promise;
        }
        return parkedDetails(currentProbeGen === 102 ? "expired" : "connected", currentProbeGen);
      },
    });

    let exitOutcome: any;
    let readyOutcome: any;
    const recovery = startSshRecovery({
      sessions: [session],
      dispatch: seams.dispatch,
      onError: seams.onError,
      subscribe: async handler => {
        emit = handler as (status: TerminalRemoteStatus) => Promise<void>;
        return () => {};
      },
      status: seams.status,
      retry,
      list: seams.list,
      onOutcome: outcome => {
        if (outcome.phase === "exited") {
          exitOutcome = outcome;
        } else if (outcome.phase === "ready") {
          readyOutcome = outcome;
        }
      },
    });
    await recovery.subscribed;

    // 1. Initial connected state at generation 100:
    const waitConnected = seams.waitForSettled(100);
    await emit({ ...sshAuthority, sessionId: "stable", state: "connected", generation: 100, failure: null, replayGap: null });
    await waitConnected;

    // 2. Ambiguous expired event arrives at generation 101; probe is held:
    currentProbeGen = 101;
    const emit101Promise = emit({ ...sshAuthority, sessionId: "stable", state: "expired", generation: 101, failure: null, replayGap: null });

    // 3. Probe 101 resolves revealing target is connected (revalidated, not exited):
    resolveProbe101(parkedDetails("connected", 101));
    await emit101Promise;
    expect(exitOutcome).toBeUndefined();
    expect(readyOutcome).toMatchObject({ phase: "ready" });

    // 4. Real genuine expired arrives at generation 102; probe confirms affirmative exit:
    currentProbeGen = 102;
    const waitExpired = seams.waitForSettled(102);
    await emit({ ...sshAuthority, sessionId: "stable", state: "expired", generation: 102, failure: null, replayGap: null });
    await waitExpired;

    expect(exitOutcome).toMatchObject({ phase: "exited" });
    expect(retry).not.toHaveBeenCalled();

    recovery.stop();
  });

  it("drops stale stream disconnected event when probe has already observed higher generation", async () => {
    let emit!: (status: TerminalRemoteStatus) => Promise<void>;
    const retry = vi.fn(async () => ({ type: "retryRemoteSessionOk" as const }));
    const seams = createMockSeams({
      status: async () => parkedDetails("connected", 400),
    });

    const recovery = startSshRecovery({
      sessions: [session],
      dispatch: seams.dispatch,
      onError: seams.onError,
      subscribe: async handler => {
        emit = handler as (status: TerminalRemoteStatus) => Promise<void>;
        return () => {};
      },
      status: seams.status,
      retry,
      list: seams.list,
    });

    await recovery.subscribed;
    await recovery.ready;

    // Probe has authoritatively observed connected at generation 400
    const dispatchCallsBeforeStaleStream = seams.dispatch.mock.calls.length;
    expect(retry).not.toHaveBeenCalled();

    // Stale stream disconnected event arrives carrying older generation 5:
    await emit({ ...sshAuthority, sessionId: "stable", state: "disconnected", generation: 5, failure: null, replayGap: null });

    // Assert: zero retry, zero extra dispatch, zero regression from connected gen 400
    expect(retry).not.toHaveBeenCalled();
    expect(seams.dispatch.mock.calls.length).toBe(dispatchCallsBeforeStaleStream);

    recovery.stop();
  });

  it("discards held expired probe when intervening connected event arrives before probe resolves", async () => {
    let emit!: (status: TerminalRemoteStatus) => Promise<void>;
    let startupResolved = false;
    let resolveExpiredProbe!: (res: RemoteSessionStatusResponse) => void;
    let expiredProbeTimeout: ReturnType<typeof setTimeout> | undefined;
    const expiredProbePromise = new Promise<RemoteSessionStatusResponse>((resolve, reject) => {
      expiredProbeTimeout = setTimeout(() => reject(new Error("Timed out waiting for probe to resolve")), 2000);
      resolveExpiredProbe = res => {
        clearTimeout(expiredProbeTimeout);
        resolve(res);
      };
    });
    expiredProbePromise.catch(() => {});

    let probeCalls = 0;
    const status = vi.fn(async (_id: string): Promise<RemoteSessionStatusResponse> => {
      probeCalls++;
      if (!startupResolved) {
        return parkedDetails("connected", 90);
      }
      return expiredProbePromise;
    });

    const seams = createMockSeams({ status });
    let exitOutcome: RecoveryOutcome | undefined;
    let readyOutcome: RecoveryOutcome | undefined;

    const recovery = startSshRecovery({
      sessions: [session],
      dispatch: seams.dispatch,
      onError: seams.onError,
      subscribe: async handler => {
        emit = handler as (status: TerminalRemoteStatus) => Promise<void>;
        return () => {};
      },
      status,
      retry: seams.status,
      list: seams.list,
      onOutcome: outcome => {
        if (outcome.phase === "exited") exitOutcome = outcome;
        if (outcome.phase === "ready") readyOutcome = outcome;
      },
    });
    await recovery.subscribed;
    await recovery.ready;
    expect(status).toHaveBeenCalledTimes(1);
    startupResolved = true;

    // 1. Initial stream expired event arrives at generation 100; retain in-flight completion:
    const expiredCompletion = emit({ ...sshAuthority, sessionId: "stable", state: "expired", generation: 100, failure: null, replayGap: null });
    expect(status).toHaveBeenCalledTimes(2);

    // 2. While expired probe is STILL HELD, a newer connected event arrives at generation 100; await its completion:
    await emit({ ...sshAuthority, sessionId: "stable", state: "connected", generation: 100, failure: null, replayGap: null });
    expect(readyOutcome).toMatchObject({ phase: "ready" });
    expect(exitOutcome).toBeUndefined();

    // 3. Now the held expired probe finally resolves with expired for gen 100; await its completion:
    resolveExpiredProbe(parkedDetails("expired", 100));
    await expiredCompletion;

    // 4. Assert: the late expired probe was DISCARDED because intervening connected arrived;
    // session must NOT be fenced or transitioned to exited!
    expect(exitOutcome).toBeUndefined();
    expect(readyOutcome).toMatchObject({ phase: "ready" });
    clearTimeout(expiredProbeTimeout);
    recovery.stop();
  });

  it("invalidates held expired probe when session is closed or rebound before probe resolves", async () => {
    let emit!: (status: TerminalRemoteStatus) => Promise<void>;
    let startupResolved = false;
    let resolveExpiredProbe!: (res: RemoteSessionStatusResponse) => void;
    let expiredProbeTimeout: ReturnType<typeof setTimeout> | undefined;
    const expiredProbePromise = new Promise<RemoteSessionStatusResponse>((resolve, reject) => {
      expiredProbeTimeout = setTimeout(() => reject(new Error("Timed out waiting for probe to resolve")), 2000);
      resolveExpiredProbe = res => {
        clearTimeout(expiredProbeTimeout);
        resolve(res);
      };
    });
    expiredProbePromise.catch(() => {});

    let probeCalls = 0;
    const status = vi.fn(async (_id: string): Promise<RemoteSessionStatusResponse> => {
      probeCalls++;
      if (!startupResolved) {
        return parkedDetails("connected", 90);
      }
      return expiredProbePromise;
    });

    const seams = createMockSeams({ status });
    let exitOutcome: RecoveryOutcome | undefined;

    const recovery = startSshRecovery({
      sessions: [session],
      dispatch: seams.dispatch,
      onError: seams.onError,
      subscribe: async handler => {
        emit = handler as (status: TerminalRemoteStatus) => Promise<void>;
        return () => {};
      },
      status,
      retry: seams.status,
      list: seams.list,
      onOutcome: outcome => {
        if (outcome.phase === "exited") exitOutcome = outcome;
      },
    });
    await recovery.subscribed;
    await recovery.ready;
    expect(status).toHaveBeenCalledTimes(1);
    startupResolved = true;

    // 1. Stream expired event arrives at generation 100; probe is held:
    const expiredCompletion = emit({ ...sshAuthority, sessionId: "stable", state: "expired", generation: 100, failure: null, replayGap: null });
    expect(status).toHaveBeenCalledTimes(2);

    // 2. Session is closed via closeSession:
    recovery.suspendSession("stable")();
    recovery.closeSession("stable");

    // 3. Now held probe resolves; await completion:
    resolveExpiredProbe(parkedDetails("expired", 100));
    await expiredCompletion;

    // 4. Assert: late expired probe discarded; no exit published
    expect(exitOutcome).toBeUndefined();
    clearTimeout(expiredProbeTimeout);
    recovery.stop();
  });

  it("catches non-structured retry errors in rearm without unhandled rejection", async () => {
    let emit: (status: any) => void = () => {};
    const nonStructuredError = new Error("IPC transport disconnected unexpectedly");
    const retry = vi.fn(async () => { throw nonStructuredError; });
    const seams = createMockSeams({
      status: async () => parkedDetails("disconnected", 400),
    });
    const { dispatch, onError } = seams;
    const recovery = startSshRecovery({
      sessions: [session],
      dispatch,
      onError,
      subscribe: async handler => { emit = handler; return () => {}; },
      status: seams.status as any,
      retry,
      list: seams.list,
    });
    await recovery.subscribed;
    const waitError = seams.waitForError(err => err === nonStructuredError);
    emit({ ...sshAuthority, sessionId: "stable", state: "disconnected", generation: 10, failure: null, replayGap: null });
    await waitError;
    expect(retry).toHaveBeenCalled();
    expect(onError).toHaveBeenCalledWith(nonStructuredError);
    recovery.stop();
  });

  it("retries subscription indefinitely on initial rejection and resumes startup on recovery", async () => {
    let subscribeAttempts = 0;
    let secondSubscribeEnteredResolve!: () => void;
    const secondSubscribeEnteredPromise = new Promise<void>(r => { secondSubscribeEnteredResolve = r; });

    let timerIdSeq = 0;
    type TimerRecord = { id: number; cb: () => void; delayMs: number };
    const timerMap = new Map<number, TimerRecord>();
    const timerWaiters: Array<(rec: TimerRecord) => void> = [];

    const subscribeMock = vi.fn(async () => {
      subscribeAttempts++;
      if (subscribeAttempts === 1) {
        throw new Error("subscription IPC socket unavailable");
      }
      secondSubscribeEnteredResolve();
      return () => {};
    });

    const mockClock = {
      now: () => Date.now(),
      setTimeout: (cb: () => void, delayMs: number) => {
        const id = ++timerIdSeq;
        const rec: TimerRecord = { id, cb, delayMs };
        timerMap.set(id, rec);
        for (const waiter of [...timerWaiters]) {
          waiter(rec);
        }
        return id;
      },
      clearTimeout: (id: number) => {
        timerMap.delete(id);
      },
      waitForTimer: (predicate: (t: TimerRecord) => boolean) => {
        for (const t of timerMap.values()) {
          if (predicate(t)) return Promise.resolve(t);
        }
        return new Promise<TimerRecord>(resolve => {
          const waiter = (t: TimerRecord) => {
            if (predicate(t)) {
              const idx = timerWaiters.indexOf(waiter);
              if (idx !== -1) timerWaiters.splice(idx, 1);
              resolve(t);
            }
          };
          timerWaiters.push(waiter);
        });
      },
    };

    const dispatch = vi.fn();
    const onError = vi.fn();
    const status = vi.fn(async () => parkedDetails("connected", 10));

    let subscriptionRetryableResolve!: () => void;
    const subscriptionRetryablePromise = new Promise<void>(r => { subscriptionRetryableResolve = r; });

    const recovery = startSshRecovery({
      sessions: [session],
      dispatch,
      onError,
      subscribe: subscribeMock as any,
      status: status as any,
      clock: mockClock as any,
      onOutcome: outcome => {
        if (outcome.backendSessionId === "stream_subscription" && outcome.phase === "retryable") {
          subscriptionRetryableResolve();
        }
      },
    });

    // Await affirmative rejection outcome signal from subscription scheduler
    await subscriptionRetryablePromise;

    // Wait for the subscription backoff timer (delayMs: 250) to be registered
    const backoffTimer = await mockClock.waitForTimer(t => t.delayMs === 250);
    expect(subscribeMock).toHaveBeenCalledTimes(1);

    // Fire the registered backoff timer callback
    timerMap.delete(backoffTimer.id);
    backoffTimer.cb();

    // Await affirmative entry of second subscription attempt
    await secondSubscribeEnteredPromise;
    expect(subscribeMock).toHaveBeenCalledTimes(2);

    await recovery.subscribed;
    await recovery.ready;
    expect(dispatch).toHaveBeenCalledWith(expect.objectContaining({
      status: expect.objectContaining({ state: "connected", generation: 10 }),
    }));
    recovery.stop();
  });

  it("drops late connected probe when stream disconnected arrived for same generation", async () => {
    let emit: (status: any) => void = () => {};
    let resolveProbe!: (value: any) => void;
    const probePromise = new Promise(resolve => { resolveProbe = resolve; });
    const status = vi.fn().mockReturnValue(probePromise);
    const seams = createMockSeams({ status: status as any });

    const recovery = startSshRecovery({
      sessions: [session],
      dispatch: seams.dispatch,
      onError: seams.onError,
      subscribe: async handler => { emit = handler; return () => {}; },
      status: status as any,
      list: seams.list,
    });
    await recovery.subscribed;

    emit({ ...sshAuthority, sessionId: "stable", state: "disconnected", generation: 20, failure: null, replayGap: null });
    const waitSettled = seams.waitForSettled(20);
    await waitSettled;

    emit({ ...sshAuthority, sessionId: "stable", state: "disconnected", generation: 21, failure: null, replayGap: null });
    const waitSettled21 = seams.waitForSettled(21);
    await waitSettled21;

    resolveProbe(parkedDetails("connected", 20));

    const waitSettled22 = seams.waitForSettled(22);
    emit({ ...sshAuthority, sessionId: "stable", state: "disconnected", generation: 22, failure: null, replayGap: null });
    await waitSettled22;

    const lastDispatch = seams.dispatch.mock.calls.at(-1)?.[0];
    expect(lastDispatch.status.state).toBe("disconnected");
    expect(lastDispatch.status.generation).toBe(22);
    recovery.stop();
  });

  it("discards late list reconcile dispatch when deadline expires while list is pending", async () => {
    let resolveList!: (value: any) => void;
    const pendingListPromise = new Promise(resolve => { resolveList = resolve; });
    const listMock = vi.fn().mockReturnValue(pendingListPromise);
    const seams = createMockSeams();

    let timerIdSeq = 0;
    const timerMap = new Map<number, () => void>();
    const mockClock = {
      now: () => Date.now(),
      setTimeout: (cb: () => void) => {
        const id = ++timerIdSeq;
        timerMap.set(id, cb);
        return id;
      },
      clearTimeout: (id: number) => {
        timerMap.delete(id);
      },
    };

    const recovery = startSshRecovery({
      sessions: [session],
      dispatch: seams.dispatch,
      onError: seams.onError,
      subscribe: async () => () => {},
      status: async () => parkedDetails("connected", 30),
      list: listMock as any,
      clock: mockClock as any,
      attemptDeadlineMs: 50,
    });
    await recovery.subscribed;

    for (const [id, cb] of [...timerMap.entries()]) {
      timerMap.delete(id);
      cb();
    }

    resolveList([{ sessionId: "stable", daemonEpoch: "stale_epoch" }]);

    const waitReconcileFence = seams.waitForSettled(31);
    seams.dispatch({ type: "SESSION_REMOTE_STATUS", status: { ...sshAuthority, sessionId: "stable", state: "connected", generation: 31, failure: null, replayGap: null }, daemonEpoch: "new" });
    await waitReconcileFence;

    const staleEpochDispatches = seams.dispatch.mock.calls.filter(([a]) => a?.daemonEpoch === "stale_epoch");
    expect(staleEpochDispatches.length).toBe(0);
    recovery.stop();
  });

  it("does not rearm on initial startup when session is already connected", async () => {
    const retry = vi.fn(async () => ({ type: "retryRemoteSessionOk" as const }));
    const status = vi.fn(async () => parkedDetails("connected", 100));
    const seams = createMockSeams();

    const recovery = startSshRecovery({
      sessions: [session],
      dispatch: seams.dispatch,
      onError: seams.onError,
      subscribe: async () => () => {},
      status: status as any,
      retry,
      list: seams.list,
    });
    await recovery.subscribed;
    await recovery.ready;

    expect(retry).not.toHaveBeenCalled();
    expect(seams.dispatch).toHaveBeenCalledWith(expect.objectContaining({
      status: expect.objectContaining({ state: "connected", generation: 100 }),
    }));
    recovery.stop();
  });

  it("maintains bounded status queries without UI rearm when transitioning ready to reconnecting", async () => {
    let emit: (status: any) => void = () => {};
    const retry = vi.fn(async () => ({ type: "retryRemoteSessionOk" as const }));
    let probeCount = 0;
    const status = vi.fn(async () => {
      probeCount++;
      return parkedDetails("reconnecting", 50 + probeCount);
    });
    const seams = createMockSeams();

    const recovery = startSshRecovery({
      sessions: [session],
      dispatch: seams.dispatch,
      onError: seams.onError,
      subscribe: async handler => { emit = handler; return () => {}; },
      status: status as any,
      retry,
      list: seams.list,
    });
    await recovery.subscribed;

    emit({ ...sshAuthority, sessionId: "stable", state: "connected", generation: 40, failure: null, replayGap: null });
    const waitConnected = seams.waitForSettled(40);
    await waitConnected;

    emit({ ...sshAuthority, sessionId: "stable", state: "reconnecting", generation: 50, failure: null, replayGap: null });
    const waitReconnecting = seams.waitForSettled(50);
    await waitReconnecting;

    expect(retry).not.toHaveBeenCalled();
    recovery.stop();
  });

  it("does not allow stale probe expired to kill newer stream connected state", async () => {
    let emit: (status: any) => void = () => {};
    let resolveProbe!: (value: any) => void;
    const probePromise = new Promise(resolve => { resolveProbe = resolve; });
    const status = vi.fn().mockReturnValue(probePromise);
    const retry = vi.fn(async () => ({ type: "retryRemoteSessionOk" as const }));
    const seams = createMockSeams({ status: status as any });

    const recovery = startSshRecovery({
      sessions: [session],
      dispatch: seams.dispatch,
      onError: seams.onError,
      subscribe: async handler => { emit = handler; return () => {}; },
      status: status as any,
      retry,
      list: seams.list,
    });
    await recovery.subscribed;

    emit({ ...sshAuthority, sessionId: "stable", state: "disconnected", generation: 10, failure: null, replayGap: null });
    const waitDisconnected = seams.waitForSettled(10);
    await waitDisconnected;

    emit({ ...sshAuthority, sessionId: "stable", state: "connected", generation: 11, failure: null, replayGap: null });
    const waitConnected = seams.waitForSettled(11);
    await waitConnected;

    resolveProbe(parkedDetails("expired", 10));

    const waitSettled12 = seams.waitForSettled(12);
    emit({ ...sshAuthority, sessionId: "stable", state: "connected", generation: 12, failure: null, replayGap: null });
    await waitSettled12;

    const lastDispatch = seams.dispatch.mock.calls.at(-1)?.[0];
    expect(lastDispatch.status.state).toBe("connected");
    expect(lastDispatch.status.generation).toBe(12);
    recovery.stop();
  });

  it("blocks immediately on disconnected authentication failure without attempting rearm", async () => {
    let emit: (status: any) => void = () => {};
    const retry = vi.fn(async () => ({ type: "retryRemoteSessionOk" as const }));
    const seams = createMockSeams();

    const recovery = startSshRecovery({
      sessions: [session],
      dispatch: seams.dispatch,
      onError: seams.onError,
      subscribe: async handler => { emit = handler; return () => {}; },
      retry,
      list: seams.list,
    });
    await recovery.subscribed;

    emit({
      ...sshAuthority,
      sessionId: "stable",
      state: "disconnected",
      generation: 15,
      failure: { kind: "authentication", message: "SSH key rejected" },
      replayGap: null,
    });
    const waitBlocked = seams.waitForSettled(15);
    await waitBlocked;

    expect(retry).not.toHaveBeenCalled();
    recovery.stop();
  });

  it("does not rearm when stale probe returns disconnected after stream arrived with auth blocked", async () => {
    let emit: (status: any) => void = () => {};
    let resolveProbe!: (value: any) => void;
    const probePromise = new Promise(resolve => { resolveProbe = resolve; });
    const status = vi.fn().mockReturnValue(probePromise);
    const retry = vi.fn(async () => ({ type: "retryRemoteSessionOk" as const }));
    const seams = createMockSeams({ status: status as any });

    const recovery = startSshRecovery({
      sessions: [session],
      dispatch: seams.dispatch,
      onError: seams.onError,
      subscribe: async handler => { emit = handler; return () => {}; },
      status: status as any,
      retry,
      list: seams.list,
    });
    await recovery.subscribed;

    emit({ ...sshAuthority, sessionId: "stable", state: "disconnected", generation: 10, failure: null, replayGap: null });
    const waitDisconnected = seams.waitForSettled(10);
    await waitDisconnected;

    emit({
      ...sshAuthority,
      sessionId: "stable",
      state: "disconnected",
      generation: 11,
      failure: { kind: "authentication", message: "Key revoked" },
      replayGap: null,
    });
    const waitBlocked = seams.waitForSettled(11);
    await waitBlocked;

    resolveProbe(parkedDetails("disconnected", 10));

    const waitSettle = seams.waitForSettled(12);
    emit({
      ...sshAuthority,
      sessionId: "stable",
      state: "disconnected",
      generation: 12,
      failure: { kind: "authentication", message: "Key revoked" },
      replayGap: null,
    });
    await waitSettle;

    expect(retry).not.toHaveBeenCalled();
    recovery.stop();
  });
});

describe("SSH recovery auto-retry limit", () => {
  const session = { id: "pane", workspaceId: "ssh:host:project", cwd: "/srv", worktree: null,
    backendSessionId: "stable", lifecycle: "running" as const, daemonEpoch: "old" };
  const authority: Pick<TerminalRemoteStatus, "daemonEpoch" | "incarnation" | "target"> = {
    daemonEpoch: "new",
    incarnation: "stable-incarnation",
    target: { kind: "ssh", hostId: "host" },
  };
  const transportFailure = { kind: "transport" as const, message: "SSH setup error" };
  const parked = (generation: number): RemoteSessionStatusResponse => ({
    type: "remoteSessionDetailsOk" as const, legacyDirectSsh: false,
    details: { ...authority, state: "disconnected", generation, failure: transportFailure,
      replayGap: null, attempts: 5, pid: 10,
      descriptor: { backendSessionId: "stable", target: { hostId: "h", ownerId: "o", backendSessionId: "remote", epoch: "1" },
        config: {}, clientRequestId: "request", remoteCursor: "0", cols: 80, rows: 24 } },
  } satisfies RemoteSessionStatusResponse);
  const streamPark = (generation: number): TerminalRemoteStatus => ({
    ...authority, sessionId: "stable", state: "disconnected", generation, failure: transportFailure, replayGap: null,
  });

  type Outcome = RecoveryOutcome & { readonly backendSessionId?: string };
  type TimerRecord = { id: number; cb: () => void; due: number };

  /** One-shot waiters with a bounded timeout; a value published before the wait is not seen. */
  function observations<T>() {
    const waiters = new Set<{ predicate: (value: T) => boolean; resolve: (value: T) => void }>();
    return {
      publish: (value: T) => {
        for (const waiter of [...waiters]) {
          if (!waiter.predicate(value)) continue;
          waiters.delete(waiter);
          waiter.resolve(value);
        }
      },
      next: (predicate: (value: T) => boolean, what: string) => new Promise<T>((resolve, reject) => {
        const waiter = {
          predicate,
          resolve: (value: T) => { clearTimeout(timer); resolve(value); },
        };
        const timer = setTimeout(() => {
          waiters.delete(waiter);
          reject(new Error(`Timed out waiting for ${what}`));
        }, 2000);
        waiters.add(waiter);
      }),
    };
  }

  function harness(status?: () => Promise<RemoteSessionStatusResponse>, backendSessionId = "stable", slowProbeIntervalMs?: number) {
    let probeGeneration = 100;
    let virtualTime = 0;
    let timerSeq = 0;
    const timers = new Map<number, TimerRecord>();
    const clock = {
      now: () => virtualTime,
      setTimeout: (cb: () => void, ms: number) => {
        const id = ++timerSeq;
        timers.set(id, { id, cb, due: virtualTime + ms });
        return id;
      },
      clearTimeout: (id: unknown) => {
        if (typeof id === "number") timers.delete(id);
      },
    };
    const outcomes = observations<Outcome>();
    const retries = observations<number>();
    const pauses = observations<boolean>();
    let retryCount = 0;
    const retry = vi.fn(async (_id: string) => {
      retries.publish(++retryCount);
      return { type: "retryRemoteSessionOk" as const };
    });
    const dispatch = vi.fn((action: any) => {
      if (action.type === "SESSION_REMOTE_RECOVERY_PAUSED") pauses.publish(action.paused);
    });
    let emit: (status: TerminalRemoteStatus) => Promise<void> | void = () => {};
    const recovery = startSshRecovery({
      sessions: [{ ...session, backendSessionId }],
      slowProbeIntervalMs,
      dispatch,
      onError: error => { throw error; },
      subscribe: async handler => { emit = handler; return () => {}; },
      status: status ?? (async () => parked(probeGeneration)),
      retry,
      list: async () => [{ sessionId: "stable", daemonEpoch: "new" }],
      clock,
      initialDelayMs: 250,
      maxDelayMs: 4000,
      backoffFactor: 2,
      onOutcome: outcome => outcomes.publish(outcome),
    });
    const pausedDispatches = (paused: boolean) => dispatch.mock.calls
      .filter(([action]) => action.type === "SESSION_REMOTE_RECOVERY_PAUSED" && action.paused === paused).length;
    /** Fires every timer due within `ms` of virtual time, in due order. */
    const advance = (ms: number) => {
      virtualTime += ms;
      for (const timer of [...timers.values()].sort((a, b) => a.due - b.due)) {
        if (timer.due > virtualTime || !timers.has(timer.id)) continue;
        timers.delete(timer.id);
        timer.cb();
      }
    };
    /** Lets the initial flight fail `SSH_AUTO_RETRY_LIMIT` times, firing each backoff timer in turn. */
    const driveToPause = async () => {
      const pausedSignal = pauses.next(paused => paused, "paused dispatch");
      let next = outcomes.next(o => o.backendSessionId === "stable" && o.phase === "retryable" && o.attempt === 1, "attempt 1");
      await recovery.subscribed;
      for (let attempt = 1; attempt <= SSH_AUTO_RETRY_LIMIT; attempt++) {
        await next;
        if (attempt === SSH_AUTO_RETRY_LIMIT) break;
        next = outcomes.next(o => o.backendSessionId === "stable" && o.phase === "retryable" && o.attempt === attempt + 1,
          `attempt ${attempt + 1}`);
        expect(timers.size).toBe(1);
        const backoff = timers.values().next().value as TimerRecord;
        advance(backoff.due - virtualTime);
      }
      await pausedSignal;
    };
    return {
      recovery, retry, dispatch, timers, retries, pauses, outcomes, advance, driveToPause, pausedDispatches,
      emit: (status: TerminalRemoteStatus) => emit(status),
      setProbeGeneration: (generation: number) => { probeGeneration = generation; },
    };
  }

  const unknownToDaemon: RemoteSessionStatusResponse = { type: "remoteSessionDetailsOk", details: null, legacyDirectSsh: false };
  const goneDispatches = (h: ReturnType<typeof harness>) => h.dispatch.mock.calls.filter(([action]) =>
    action.type === "SESSION_REMOTE_STATUS" && action.status.state === "expired" && action.status.failure?.kind === "missing").length;

  it("settles a session the daemon confirms missing as gone instead of pausing on it", async () => {
    const h = harness(async () => unknownToDaemon);
    try {
      const first = h.outcomes.next(o => o.backendSessionId === "stable" && o.phase === "retryable" && o.attempt === 1, "attempt 1");
      const exited = h.outcomes.next(o => o.backendSessionId === "stable" && o.phase === "exited", "exit");
      await h.recovery.subscribed;
      expect(await first).toMatchObject({ reason: "owner_unknown" });
      expect(goneDispatches(h)).toBe(0);
      expect(h.timers.size).toBe(1);
      h.advance(4000);
      await exited;
      expect(goneDispatches(h)).toBe(1);
      expect(h.retry).toHaveBeenCalledTimes(SSH_MISSING_CONFIRMATIONS);
      expect(h.pausedDispatches(true)).toBe(0);
      expect(h.timers.size).toBe(0);
    } finally {
      h.recovery.stop();
    }
  });

  it("never calls a pending pane gone because this daemon does not know its session", async () => {
    // As gone, a plain shell would be replaced by a new one that nobody asked for.
    const pending = "ssh-pending:4:hostended";
    const h = harness(async () => unknownToDaemon, pending, 30_000);
    try {
      const paused = h.pauses.next(value => value, "paused dispatch");
      let next = h.outcomes.next(o => o.backendSessionId === pending && o.phase === "retryable" && o.attempt === 1, "attempt 1");
      await h.recovery.subscribed;
      for (let attempt = 1; attempt < SSH_AUTO_RETRY_LIMIT; attempt++) {
        await next;
        next = h.outcomes.next(o => o.backendSessionId === pending && o.phase === "retryable" && o.attempt === attempt + 1, `attempt ${attempt + 1}`);
        h.advance(4000);
      }
      await next;
      await paused;
      for (let probe = 1; probe <= SSH_MISSING_CONFIRMATIONS; probe++) {
        const dialed = h.retries.next(count => count === SSH_AUTO_RETRY_LIMIT + probe, `slow probe ${probe}`);
        h.advance(30_000);
        await dialed;
        await vi.waitFor(() => expect(h.timers.size).toBe(1));
      }
      expect(goneDispatches(h)).toBe(0);
    } finally {
      h.recovery.stop();
    }
  });

  it("restarts the missing confirmation after any observation that the daemon knows the session", async () => {
    // Each attempt probes, re-arms and probes again: attempts 1 and 3 see `missing`, attempt 2 a
    // parked transport. Two non-consecutive misses must not settle the pane.
    let probes = 0;
    const h = harness(async () => {
      probes += 1;
      return probes <= 2 || (probes > 4 && probes <= 6) ? unknownToDaemon : parked(100);
    });
    try {
      let next = h.outcomes.next(o => o.backendSessionId === "stable" && o.phase === "retryable" && o.attempt === 1, "attempt 1");
      await h.recovery.subscribed;
      for (let attempt = 1; attempt < 3; attempt++) {
        await next;
        next = h.outcomes.next(o => o.backendSessionId === "stable" && o.phase === "retryable" && o.attempt === attempt + 1, `attempt ${attempt + 1}`);
        h.advance(4000);
      }
      expect(await next).toMatchObject({ reason: "owner_unknown" });
      expect(probes).toBe(6);
      expect(goneDispatches(h)).toBe(0);
    } finally {
      h.recovery.stop();
    }
  });

  it("keeps retrying at the slow capped interval after the limit even without explicit slowProbeIntervalMs", async () => {
    const h = harness();
    try {
      await h.driveToPause();
      expect(h.retry).toHaveBeenCalledTimes(SSH_AUTO_RETRY_LIMIT);
      expect(h.pausedDispatches(true)).toBe(1);
      expect(h.dispatch).toHaveBeenCalledWith({ type: "SESSION_REMOTE_RECOVERY_PAUSED", backendSessionId: "stable", paused: true });
      // Slow background probe is always scheduled at SSH_PAUSED_PROBE_INTERVAL_MS and keeps retrying forever.
      expect(h.timers.size).toBe(1);
      for (let probe = 1; probe <= 3; probe++) {
        const dialed = h.retries.next(count => count === SSH_AUTO_RETRY_LIMIT + probe, `default slow probe ${probe}`);
        h.advance(SSH_PAUSED_PROBE_INTERVAL_MS);
        await dialed;
        await vi.waitFor(() => expect(h.timers.size).toBe(1));
      }
      expect(h.retry).toHaveBeenCalledTimes(SSH_AUTO_RETRY_LIMIT + 3);
      expect(h.pausedDispatches(true)).toBe(1);
      expect(h.pausedDispatches(false)).toBe(0);
      expect(h.dispatch.mock.calls.some(([action]) => action.type === "REMOTE_SESSION_GONE" || action.type === "REBIND_SESSION_BACKEND")).toBe(false);
    } finally {
      h.recovery.stop();
    }
  });

  it("stops slow probing when a login-refused authentication failure occurs", async () => {
    let authRejected = false;
    const h = harness(async () => authRejected
      ? {
          type: "remoteSessionDetailsOk",
          details: { ...parked(100).details!, failure: { kind: "authentication", message: "SSH key rejected" } },
          legacyDirectSsh: false,
        }
      : parked(100));
    try {
      await h.driveToPause();
      expect(h.timers.size).toBe(1);
      authRejected = true;
      h.advance(SSH_PAUSED_PROBE_INTERVAL_MS);
      await vi.waitFor(() => expect(h.dispatch).toHaveBeenCalledWith(expect.objectContaining({
        type: "SESSION_REMOTE_STATUS",
        status: expect.objectContaining({
          sessionId: "stable",
          state: "disconnected",
          failure: { kind: "authentication", message: "SSH key rejected" },
        }),
      })));
      expect(h.timers.size).toBe(0);
      const retriesBefore = h.retry.mock.calls.length;
      h.advance(10 * SSH_PAUSED_PROBE_INTERVAL_MS);
      expect(h.retry).toHaveBeenCalledTimes(retriesBefore);
    } finally {
      h.recovery.stop();
    }
  });

  it("ignores repeats of the parked status while paused", async () => {
    const h = harness();
    try {
      await h.driveToPause();
      const dispatched = h.dispatch.mock.calls.length;
      for (let i = 0; i < 1000; i++) await h.emit(streamPark(100));
      expect(h.retry).toHaveBeenCalledTimes(SSH_AUTO_RETRY_LIMIT);
      expect(h.pausedDispatches(false)).toBe(0);
      expect(h.dispatch.mock.calls.length).toBe(dispatched);
      expect(h.timers.size).toBe(1);
    } finally {
      h.recovery.stop();
    }
  });

  it("resumes and dials again on a higher-generation status", async () => {
    const h = harness();
    try {
      await h.driveToPause();
      const resumed = h.pauses.next(paused => !paused, "resumed dispatch");
      const dialed = h.retries.next(count => count === SSH_AUTO_RETRY_LIMIT + 1, "retry after resume");
      h.setProbeGeneration(101);
      await h.emit(streamPark(101));
      await resumed;
      await dialed;
      expect(h.pausedDispatches(false)).toBe(1);
    } finally {
      h.recovery.stop();
    }
  });

  it("resumes every paused session when the browser comes back online", async () => {
    const h = harness();
    try {
      await h.driveToPause();
      const resumed = h.pauses.next(paused => !paused, "resumed dispatch");
      const dialed = h.retries.next(count => count === SSH_AUTO_RETRY_LIMIT + 1, "retry after online");
      window.dispatchEvent(new Event("online"));
      await resumed;
      await dialed;
      expect(h.pausedDispatches(false)).toBe(1);
    } finally {
      h.recovery.stop();
    }
    // A stopped recovery no longer listens for `online`.
    const calls = h.dispatch.mock.calls.length;
    window.dispatchEvent(new Event("online"));
    expect(h.dispatch.mock.calls.length).toBe(calls);
  });

  it("clears the pause on connected without dialing", async () => {
    const h = harness();
    try {
      await h.driveToPause();
      const resumed = h.pauses.next(paused => !paused, "resumed dispatch");
      await h.emit({ ...authority, sessionId: "stable", state: "connected", generation: 101, failure: null, replayGap: null });
      await resumed;
      expect(h.retry).toHaveBeenCalledTimes(SSH_AUTO_RETRY_LIMIT);
      expect(h.timers.size).toBe(0);
    } finally {
      h.recovery.stop();
    }
  });

  it("clears a pause left by a previous recovery instance, which no longer holds", () => {
    const dispatch = vi.fn();
    const recovery = startSshRecovery({
      sessions: [{ ...session, remoteAutoRetryPaused: true }],
      dispatch,
      onError: error => { throw error; },
      subscribe: () => new Promise<() => void>(() => {}),
      status: () => new Promise<RemoteSessionStatusResponse>(() => {}),
    });
    expect(dispatch).toHaveBeenCalledExactlyOnceWith({ type: "SESSION_REMOTE_RECOVERY_PAUSED", backendSessionId: "stable", paused: false });
    recovery.stop();
  });

  it("resumes paused recovery when the window regains focus", async () => {
    const h = harness();
    try {
      await h.driveToPause();
      const resumed = h.pauses.next(paused => !paused, "resumed dispatch on focus");
      const dialed = h.retries.next(count => count === SSH_AUTO_RETRY_LIMIT + 1, "retry after focus");
      window.dispatchEvent(new Event("focus"));
      await resumed;
      await dialed;
      expect(h.pausedDispatches(false)).toBe(1);
    } finally {
      h.recovery.stop();
    }
  });

  it("slow-probes paused SSH sessions across long outages and reconnects once the host returns", async () => {
    let virtualTime = 0;
    let nextTimerId = 1;
    const timers = new Map<number, { id: number; cb: () => void; due: number }>();
    const clock: RecoveryClock = {
      now: () => virtualTime,
      setTimeout: (cb, ms) => {
        const id = nextTimerId++;
        timers.set(id, { id, cb, due: virtualTime + ms });
        return id;
      },
      clearTimeout: (id: unknown) => {
        if (typeof id === "number") timers.delete(id);
      },
    };
    const outcomes = observations<Outcome>();
    const pauses = observations<boolean>();
    let hostOnline = false;
    let retryCount = 0;
    let emitStream: ((status: TerminalRemoteStatus) => void) | null = null;
    const retry = vi.fn(async () => {
      retryCount += 1;
      // Mirror production daemon behavior: retryRemoteSession emits a `reconnecting` stream frame.
      emitStream?.({
        sessionId: "stable",
        state: "reconnecting",
        generation: 100,
        failure: null,
        replayGap: null,
      });
      return { type: "retryRemoteSessionOk" as const };
    });
    const dispatch = vi.fn((action: any) => {
      if (action.type === "SESSION_REMOTE_RECOVERY_PAUSED") pauses.publish(action.paused);
    });
    const recovery = startSshRecovery({
      sessions: [session],
      dispatch,
      onError: error => { throw error; },
      subscribe: async (handler) => {
        emitStream = handler;
        return () => { emitStream = null; };
      },
      status: async () => hostOnline
        ? { type: "remoteSessionDetailsOk", details: { ...parked(101).details!, state: "connected", generation: 101, failure: null }, legacyDirectSsh: false }
        : parked(100),
      retry,
      list: async () => [{ sessionId: "stable", daemonEpoch: "new" }],
      clock,
      initialDelayMs: 250,
      maxDelayMs: 4000,
      backoffFactor: 2,
      slowProbeIntervalMs: SSH_PAUSED_PROBE_INTERVAL_MS,
      onOutcome: outcome => outcomes.publish(outcome),
    });
    const advance = (ms: number) => {
      virtualTime += ms;
      for (const timer of [...timers.values()].sort((a, b) => a.due - b.due)) {
        if (timer.due > virtualTime || !timers.has(timer.id)) continue;
        timers.delete(timer.id);
        timer.cb();
      }
    };

    try {
      const pausedSignal = pauses.next(paused => paused, "paused");
      let next = outcomes.next(o => o.backendSessionId === "stable" && o.phase === "retryable" && o.attempt === 1, "attempt 1");
      await recovery.subscribed;
      for (let attempt = 1; attempt <= SSH_AUTO_RETRY_LIMIT; attempt++) {
        await next;
        if (attempt === SSH_AUTO_RETRY_LIMIT) break;
        next = outcomes.next(o => o.backendSessionId === "stable" && o.phase === "retryable" && o.attempt === attempt + 1, `attempt ${attempt + 1}`);
        const backoff = [...timers.values()][0];
        advance(backoff.due - virtualTime);
      }
      await pausedSignal;
      expect(retryCount).toBe(SSH_AUTO_RETRY_LIMIT);
      // One slow-probe timer is scheduled at SSH_PAUSED_PROBE_INTERVAL_MS (30s).
      expect(timers.size).toBe(1);

      // Still offline after 30s: slow probe runs once and reschedules without flapping paused state.
      advance(SSH_PAUSED_PROBE_INTERVAL_MS);
      await vi.waitFor(() => expect(retryCount).toBe(SSH_AUTO_RETRY_LIMIT + 1));
      await vi.waitFor(() => expect(timers.size).toBe(1));

      // Host comes back at 60s: next slow probe connects and clears paused state automatically.
      hostOnline = true;
      const resumed = pauses.next(paused => !paused, "resumed after slow probe");
      advance(SSH_PAUSED_PROBE_INTERVAL_MS);
      await resumed;
      expect(dispatch).toHaveBeenCalledWith(expect.objectContaining({
        type: "SESSION_REMOTE_STATUS",
        status: expect.objectContaining({ sessionId: "stable", state: "connected", generation: 101 }),
      }));
      expect(timers.size).toBe(0);
    } finally {
      recovery.stop();
    }
  });

  it("stores the pause on the SSH session and clears it on connected", () => {
    const state: WorkspaceState = { worktrees: [], activeWorktreePath: "/srv", layout: createLayoutState(),

      sessions: { pane: { ...session, remoteConnectionState: "disconnected", remoteGeneration: 100 } } };
    const pausedState = workspaceReducer(state, { type: "SESSION_REMOTE_RECOVERY_PAUSED", backendSessionId: "stable", paused: true });
    expect(pausedState.sessions.pane.remoteAutoRetryPaused).toBe(true);
    expect(workspaceReducer(pausedState, { type: "SESSION_REMOTE_RECOVERY_PAUSED", backendSessionId: "stable", paused: true })).toBe(pausedState);
    expect(workspaceReducer(state, { type: "SESSION_REMOTE_RECOVERY_PAUSED", backendSessionId: "other", paused: true })).toBe(state);

    const connected = workspaceReducer(pausedState, { type: "SESSION_REMOTE_STATUS",
      status: { ...authority, sessionId: "stable", state: "connected", generation: 100, failure: null, replayGap: null } });
    expect(connected.sessions.pane.remoteConnectionState).toBe("connected");
    expect("remoteAutoRetryPaused" in connected.sessions.pane).toBe(false);

    const unpaused = workspaceReducer(pausedState, { type: "SESSION_REMOTE_RECOVERY_PAUSED", backendSessionId: "stable", paused: false });
    expect("remoteAutoRetryPaused" in unpaused.sessions.pane).toBe(false);
  });
});

describe("coalesceListCalls", () => {
  it("runs one call at a time and serves every caller that arrived mid-flight from one follow-up", async () => {
    const resolvers: Array<(value: number) => void> = [];
    const list = vi.fn(() => new Promise<number>(resolve => { resolvers.push(resolve); }));
    const coalesced = coalesceListCalls(list);

    const first = coalesced();
    const burst = Array.from({ length: 50 }, () => coalesced());
    expect(list).toHaveBeenCalledTimes(1);

    resolvers[0](1);
    await expect(first).resolves.toBe(1);
    await vi.waitFor(() => expect(list).toHaveBeenCalledTimes(2));
    resolvers[1](2);
    await expect(Promise.all(burst)).resolves.toEqual(Array(50).fill(2));
    expect(list).toHaveBeenCalledTimes(2);
  });

  it("still issues the follow-up when the in-flight call fails", async () => {
    let calls = 0;
    const coalesced = coalesceListCalls(async () => {
      calls += 1;
      if (calls === 1) throw new Error("daemon busy");
      return calls;
    });
    const first = coalesced();
    const second = coalesced();
    await expect(first).rejects.toThrow("daemon busy");
    await expect(second).resolves.toBe(2);
    await expect(coalesced()).resolves.toBe(3);
  });
});
