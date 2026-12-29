import { afterEach, describe, expect, it, vi } from "vitest";
import {
  canReplaceShellSession,
  clearShellReplacementInflightForTests,
  reconnectLocalSession,
  replaceExitedShellSession,
  restartPaneSession,
  type RestartPaneOptions,
  type ShellReplacementDependencies,
} from "./shellReplacement";
import type { TerminalSession } from "./types";
import { PROJECTS_STORAGE_KEY } from "./storageKeys";

afterEach(clearShellReplacementInflightForTests);
// Paired replacement tests register a project record; leaving one behind would let a later test
// pass on another test's registration.
afterEach(() => localStorage.removeItem(PROJECTS_STORAGE_KEY));
const PAIRED_WORKSPACE = "daemon:111122223333444455556666777788889999aaaabbbbccccddddeeeeffff0000";
const seedPairedProject = (workspaceId = PAIRED_WORKSPACE) =>
  localStorage.setItem(
    PROJECTS_STORAGE_KEY,
    JSON.stringify([
      {
        workspaceId,
        remoteWorkspaceId: "project-remote-1",
        target: { kind: "pairedDaemon", hostId: "host-relay-1" },
      },
    ]),
  );
describe("shell replacement", () => {
  it("replaces a local session stuck reconnecting to a backend that never comes back", async () => {
    const session: TerminalSession = { id: "pane", workspaceId: "local-ws", cwd: "/repo", worktree: null, backendSessionId: "dead-pty", lifecycle: "running", remoteConnectionState: "reconnecting", agentType: "omo" };
    const spawn = vi.fn().mockResolvedValue({ sessionId: "new-pty", session: { cwd: "/repo" }, daemonEpoch: "epoch-1" });
    const dispatch = vi.fn();
    const result = await replaceExitedShellSession("pane", { getSessions: () => ({ pane: session }), spawn, dispatch }, { clearAgent: true });
    expect(result.sessionId).toBe("new-pty");
    expect(dispatch).toHaveBeenCalledWith(expect.objectContaining({ type: "REBIND_SESSION_BACKEND", sessionId: "pane", backendSessionId: "new-pty", clearAgent: true }));
  });

  it("discards the new shell when recovery reattaches the reconnecting session first", async () => {
    let session: TerminalSession = { id: "pane", workspaceId: "local-ws", cwd: "/repo", worktree: null, backendSessionId: "live-pty", lifecycle: "running", remoteConnectionState: "reconnecting" };
    const spawn = vi.fn().mockImplementation(async () => {
      session = { ...session, remoteConnectionState: undefined };
      return { sessionId: "new-pty", session: { cwd: "/repo" }, daemonEpoch: "epoch-1" };
    });
    const close = vi.fn().mockResolvedValue(undefined);
    const dispatch = vi.fn();
    await expect(replaceExitedShellSession("pane", { getSessions: () => ({ pane: session }), spawn, dispatch, close })).rejects.toMatchObject({ code: "AGENT_RESUME_INVALID" });
    expect(close).toHaveBeenCalledWith("new-pty");
    expect(dispatch).not.toHaveBeenCalled();
  });

  it("keeps the new shell when another pane adopted it before the replacement was given up", async () => {
    const session: TerminalSession = { id: "pane", workspaceId: "local-ws", cwd: "/repo", worktree: null, backendSessionId: "live-pty", lifecycle: "running", remoteConnectionState: "reconnecting" };
    let sessions: Record<string, TerminalSession> = { pane: session };
    const spawn = vi.fn().mockImplementation(async () => {
      sessions = {
        pane: { ...session, remoteConnectionState: undefined },
        adopted: { ...session, id: "adopted", backendSessionId: "new-pty", remoteConnectionState: undefined },
      };
      return { sessionId: "new-pty", session: { cwd: "/repo" }, daemonEpoch: "epoch-1" };
    });
    const close = vi.fn().mockResolvedValue(undefined);
    await expect(replaceExitedShellSession("pane", { getSessions: () => sessions, spawn, dispatch: vi.fn(), close })).rejects.toMatchObject({ code: "AGENT_RESUME_INVALID" });
    expect(close).not.toHaveBeenCalled();
  });

  it.each([null, "claude"])("never replaces an SSH shell or agent (%s)", async agentType => {
    const session: TerminalSession = { id: "pane", workspaceId: "ssh:host:project", cwd: "/srv", worktree: null, backendSessionId: null, lifecycle: "exited", agentType };
    const spawn = vi.fn();
    const dispatch = vi.fn();
    await expect(replaceExitedShellSession("pane", { getSessions: () => ({ pane: session }), spawn, dispatch })).rejects.toMatchObject({ code: "AGENT_RESUME_INVALID" });
    expect(spawn).not.toHaveBeenCalled();
    expect(dispatch).not.toHaveBeenCalled();
  });

  it.each([
    ["reconnecting", { backendSessionId: "ssh-1", lifecycle: "running" as const, remoteConnectionState: "reconnecting" as const }],
    ["disconnected", { backendSessionId: "ssh-1", lifecycle: "running" as const, remoteConnectionState: "disconnected" as const }],
    ["missing", { backendSessionId: "ssh-1", lifecycle: "running" as const, remoteConnectionState: "missing" as const }],
    ["expired", { backendSessionId: "ssh-1", lifecycle: "running" as const, remoteConnectionState: "expired" as const }],
    ["legacyLost", { backendSessionId: "ssh-1", lifecycle: "running" as const, remoteConnectionState: "legacyLost" as const }],
    ["failed spawn", { backendSessionId: null, lifecycle: "exited" as const, remoteConnectionState: "disconnected" as const, recoveryState: { phase: "exited" as const, reason: "SSH_NODE_INSTALL_FAILED" } }],
  ])("allows explicit SSH escape replacement for %s panes", async (_label, overrides) => {
    const session: TerminalSession = {
      id: "pane",
      workspaceId: "ssh:host:project",
      cwd: "/srv",
      worktree: null,
      agentType: "claude",
      ...overrides,
    };
    const spawn = vi.fn().mockResolvedValue({ sessionId: "ssh-new", session: { cwd: "/srv" }, daemonEpoch: "epoch-2" });
    const dispatch = vi.fn();
    const result = await replaceExitedShellSession(
      "pane",
      { getSessions: () => ({ pane: session }), spawn, dispatch },
      { clearAgent: true, allowSshEscape: true },
    );
    expect(result.sessionId).toBe("ssh-new");
    expect(spawn).toHaveBeenCalledWith(expect.objectContaining({ workspaceId: "ssh:host:project", cwd: "/srv" }));
    expect(dispatch).toHaveBeenCalledWith(expect.objectContaining({
      type: "REBIND_SESSION_BACKEND",
      sessionId: "pane",
      backendSessionId: "ssh-new",
      clearAgent: true,
    }));
  });

  describe("an SSH pane that does not know its terminal", () => {
    const pane = (overrides: Partial<TerminalSession> = {}): TerminalSession => ({
      id: "pane", workspaceId: "ssh:host:project", cwd: "/srv", worktree: null, backendSessionId: null, lifecycle: "exited",
      remoteConnectionState: "disconnected", recoveryState: { phase: "startFailed", reason: "First failure" }, ...overrides,
    });
    const live = {
      sessionId: "daemon-session:live", daemonEpoch: "7",
      session: { sessionId: "daemon-session:live", cwd: "/srv", cols: 80, rows: 24, running: true, incarnation: "life" },
    };
    const start = (overrides: Partial<ShellReplacementDependencies>, session = pane()) => {
      const spawn = vi.fn().mockResolvedValue({ sessionId: "ssh-new", session: { cwd: "/srv" }, daemonEpoch: "8" });
      const dispatch = vi.fn();
      const close = vi.fn().mockResolvedValue(undefined);
      const result = replaceExitedShellSession(session.id,
        { getSessions: () => ({ [session.id]: session }), spawn, dispatch, close, ...overrides }, { allowSshEscape: true });
      return { result, spawn, dispatch, close };
    };

    it("attaches to the running terminal and starts no shell", async () => {
      const { result, spawn, dispatch } = start({ adopt: async () => live });
      await expect(result).resolves.toBe(live);
      expect(spawn).not.toHaveBeenCalled();
      expect(dispatch).toHaveBeenCalledWith(expect.objectContaining({ type: "REBIND_SESSION_BACKEND", backendSessionId: live.sessionId, incarnation: "life" }));
    });

    it("never closes the running terminal when the pane could not be saved", async () => {
      const { result, close } = start({ adopt: async () => live, persist: async () => { throw { code: "IO_ERROR", message: "Disk full" }; } });
      await expect(result).rejects.toMatchObject({ message: "Disk full" });
      expect(close).not.toHaveBeenCalled();
    });

    it("starts a shell once the machine lists none", async () => {
      const { result, spawn } = start({ adopt: async () => null });
      await expect(result).resolves.toMatchObject({ sessionId: "ssh-new" });
      expect(spawn).toHaveBeenCalledTimes(1);
    });

    it("starts nothing while the machine does not say", async () => {
      const { result, spawn } = start({ adopt: async () => { throw { code: "WORKTREE_PANES_UNKNOWN", message: "Not checked yet" }; } });
      await expect(result).rejects.toMatchObject({ code: "WORKTREE_PANES_UNKNOWN" });
      expect(spawn).not.toHaveBeenCalled();
    });

    it.each<Partial<TerminalSession>>([
      { recoveryState: { phase: "exited", reason: "remote_session_gone" } },
      { remoteConnectionState: "expired" },
      { backendSessionId: "standby:pane" },
    ])("asks for a running terminal after a recorded end too (%o)", async (ended) => {
      const { result, spawn } = start({ adopt: async () => live }, pane(ended));
      await expect(result).resolves.toBe(live);
      expect(spawn).not.toHaveBeenCalled();
    });

    it("gives one running terminal to one of two panes", async () => {
      const adopt: ShellReplacementDependencies["adopt"] = async (_pane, claim) => (claim(live.sessionId) ? live : null);
      const first = start({ adopt }, pane({ id: "first" }));
      const second = start({ adopt }, pane({ id: "second" }));
      await expect(first.result).resolves.toBe(live);
      await expect(second.result).resolves.toMatchObject({ sessionId: "ssh-new" });
    });
  });

  it("refuses explicit SSH escape when the pane is connected or recovery-blocked, and discards spawn if reconnect wins the race", async () => {
    const connected: TerminalSession = {
      id: "pane",
      workspaceId: "ssh:host:project",
      cwd: "/srv",
      worktree: null,
      backendSessionId: "ssh-live",
      lifecycle: "running",
      remoteConnectionState: "connected",
    };
    const blocked: TerminalSession = {
      ...connected,
      remoteConnectionState: "disconnected",
      recoveryState: { phase: "blocked", reason: "identity conflict" },
    };
    const spawnNoop = vi.fn();
    // Replacing it would close a session another device is using.
    const openElsewhere: TerminalSession = {
      ...connected,
      remoteConnectionState: "disconnected",
      remoteAutoRetryPaused: true,
      remoteFailure: { kind: "disconnected", message: "CONTROL_CONFLICT", holder: "Studio", takeover: true },
    };
    for (const target of [connected, blocked, openElsewhere]) {
      await expect(
        replaceExitedShellSession("pane", { getSessions: () => ({ pane: target }), spawn: spawnNoop, dispatch: vi.fn() }, { allowSshEscape: true }),
      ).rejects.toMatchObject({ code: "AGENT_RESUME_INVALID" });
    }
    expect(spawnNoop).not.toHaveBeenCalled();

    let racing: TerminalSession = { ...connected, remoteConnectionState: "reconnecting" };
    const spawn = vi.fn().mockImplementation(async () => {
      racing = { ...racing, remoteConnectionState: "connected" };
      return { sessionId: "ssh-redundant", session: { cwd: "/srv" }, daemonEpoch: "epoch-2" };
    });
    const close = vi.fn().mockResolvedValue(undefined);
    const dispatch = vi.fn();
    await expect(
      replaceExitedShellSession("pane", { getSessions: () => ({ pane: racing }), spawn, close, dispatch }, { allowSshEscape: true }),
    ).rejects.toMatchObject({ code: "AGENT_RESUME_INVALID" });
    expect(close).toHaveBeenCalledWith("ssh-redundant");
    expect(dispatch).not.toHaveBeenCalled();
  });

  it("replaces an exited local shell session when backendSessionId is still set", async () => {
    const session: TerminalSession = { id: "pane", workspaceId: "local-ws", cwd: "/repo", worktree: null, backendSessionId: "exited-pty", lifecycle: "exited" };
    const spawn = vi.fn().mockResolvedValue({ sessionId: "new-pty", session: { cwd: "/repo" }, daemonEpoch: "epoch-1" });
    const dispatch = vi.fn();
    const result = await replaceExitedShellSession("pane", { getSessions: () => ({ pane: session }), spawn, dispatch });
    expect(result.sessionId).toBe("new-pty");
    expect(dispatch).toHaveBeenCalledWith({
      type: "REBIND_SESSION_BACKEND",
      sessionId: "pane",
      backendSessionId: "new-pty",
      cwd: "/repo",
      daemonEpoch: "epoch-1",
      clearAgent: undefined,
    });
  });

  it("allows replacing an exited agent session when clearAgent is true", async () => {
    const session: TerminalSession = { id: "pane", workspaceId: "local-ws", cwd: "/repo", worktree: null, backendSessionId: null, lifecycle: "exited", agentType: "copilot" };
    const spawn = vi.fn().mockResolvedValue({ sessionId: "new-pty", session: { cwd: "/repo" }, daemonEpoch: "epoch-1" });
    const dispatch = vi.fn();
    const result = await replaceExitedShellSession("pane", { getSessions: () => ({ pane: session }), spawn, dispatch }, { clearAgent: true });
    expect(result.sessionId).toBe("new-pty");
    expect(dispatch).toHaveBeenCalledWith({
      type: "REBIND_SESSION_BACKEND",
      sessionId: "pane",
      backendSessionId: "new-pty",
      cwd: "/repo",
      daemonEpoch: "epoch-1",
      clearAgent: true,
    });
  });

  it("refuses to replace a paired shell whose project this machine has not registered", async () => {
    // The proxy backend keeps serving the pane after its exit, so only the missing project record
    // stands between this pane and a shell with nowhere to start.
    const session: TerminalSession = {
      id: "pane",
      workspaceId: PAIRED_WORKSPACE,
      cwd: "/remote/path",
      worktree: null,
      backendSessionId: "proxy-live-id",
      lifecycle: "exited",
    };
    const spawn = vi.fn();
    const dispatch = vi.fn();
    await expect(
      replaceExitedShellSession("pane", { getSessions: () => ({ pane: session }), spawn, dispatch }),
    ).rejects.toMatchObject({ code: "AGENT_RESUME_INVALID" });
    expect(spawn).not.toHaveBeenCalled();
    expect(dispatch).not.toHaveBeenCalled();
  });

  it("replaces an exited paired shell session with pairedDaemon startup", async () => {
    const pairedWs = PAIRED_WORKSPACE;
    seedPairedProject(pairedWs);
    const session: TerminalSession = {
      id: "pane",
      workspaceId: pairedWs,
      cwd: "/remote/path",
      worktree: null,
      backendSessionId: null,
      lifecycle: "exited",
    };
    const spawn = vi.fn().mockResolvedValue({
      sessionId: "daemon-session:abc",
      session: { cwd: "/remote/path" },
      daemonEpoch: "epoch-remote",
    });
    const dispatch = vi.fn();
    const result = await replaceExitedShellSession("pane", {
      getSessions: () => ({ pane: session }),
      spawn,
      dispatch,
    });
    expect(result.sessionId).toBe("daemon-session:abc");
    expect(spawn).toHaveBeenCalledWith(
      expect.objectContaining({
        workspaceId: pairedWs,
        startup: {
          kind: "pairedDaemon",
          hostId: "host-relay-1",
          remoteWorkspaceId: "project-remote-1",
        },
      }),
    );
    expect(dispatch).toHaveBeenCalledWith({
      type: "REBIND_SESSION_BACKEND",
      sessionId: "pane",
      backendSessionId: "daemon-session:abc",
      cwd: "/remote/path",
      daemonEpoch: "epoch-remote",
      clearAgent: undefined,
    });
  });

  describe("reconnectLocalSession", () => {
    it("rebinds with live daemonEpoch and incarnation without dispatching LOCAL_SESSIONS_RECONCILED when backend is alive", async () => {
      const session: TerminalSession = {
        id: "pane",
        workspaceId: "local-ws",
        cwd: "/repo",
        worktree: null,
        backendSessionId: "live-backend-pty",
        lifecycle: "exited",
        daemonEpoch: "epoch-old",
        incarnation: "inc-1",
      };
      const list = vi.fn().mockResolvedValue([
        {
          sessionId: "live-backend-pty",
          daemonEpoch: "epoch-new",
          incarnation: "inc-1",
          running: true,
        },
      ]);
      const dispatch = vi.fn();
      const persist = vi.fn();
      const openNewShell = vi.fn();

      await reconnectLocalSession("pane", {
        getSessions: () => ({ pane: session }),
        list,
        dispatch,
        persist,
        openNewShell,
      });

      expect(dispatch).toHaveBeenCalledWith({
        type: "REBIND_SESSION_BACKEND",
        sessionId: "pane",
        backendSessionId: "live-backend-pty",
        cwd: "/repo",
        daemonEpoch: "epoch-new",
        incarnation: "inc-1",
      });
      expect(persist).toHaveBeenCalledWith(
        expect.objectContaining({
          id: "pane",
          backendSessionId: "live-backend-pty",
          daemonEpoch: "epoch-new",
          incarnation: "inc-1",
        }),
      );
      expect(openNewShell).not.toHaveBeenCalled();
      expect(
        dispatch.mock.calls.some(([action]) => (action as any).type === "LOCAL_SESSIONS_RECONCILED"),
      ).toBe(false);
    });

    it("does not fall back to openNewShell when backend session is absent or not running on daemon (zero spawn INV-1)", async () => {
      const session: TerminalSession = {
        id: "pane",
        workspaceId: "local-ws",
        cwd: "/repo",
        worktree: null,
        backendSessionId: "dead-backend-pty",
        lifecycle: "exited",
      };
      const list = vi.fn().mockResolvedValue([
        { sessionId: "dead-backend-pty", running: false },
      ]);
      const dispatch = vi.fn();
      const openNewShell = vi.fn();

      await reconnectLocalSession("pane", {
        getSessions: () => ({ pane: session }),
        list,
        dispatch,
        openNewShell,
      });

      expect(openNewShell).not.toHaveBeenCalled();
      expect(dispatch).not.toHaveBeenCalled();
    });

    it("does not fall back to openNewShell when list throws an error (query error zero spawn)", async () => {
      const session: TerminalSession = {
        id: "pane",
        workspaceId: "local-ws",
        cwd: "/repo",
        worktree: null,
        backendSessionId: "any-pty",
        lifecycle: "exited",
      };
      const list = vi.fn().mockRejectedValue(new Error("daemon unreachable"));
      const dispatch = vi.fn();
      const openNewShell = vi.fn();

      await reconnectLocalSession("pane", {
        getSessions: () => ({ pane: session }),
        list,
        dispatch,
        openNewShell,
      });

      expect(openNewShell).not.toHaveBeenCalled();
      expect(dispatch).not.toHaveBeenCalled();
    });

    it("falls back to openNewShell only when session has no backendSessionId (legitimate never-created session)", async () => {
      const session: TerminalSession = {
        id: "pane",
        workspaceId: "local-ws",
        cwd: "/repo",
        worktree: null,
        backendSessionId: null,
        lifecycle: "exited",
      };
      const list = vi.fn().mockResolvedValue([]);
      const dispatch = vi.fn();
      const openNewShell = vi.fn();

      await reconnectLocalSession("pane", {
        getSessions: () => ({ pane: session }),
        list,
        dispatch,
        openNewShell,
      });

      expect(openNewShell).toHaveBeenCalledWith("pane");
      expect(dispatch).not.toHaveBeenCalled();
    });

    it("rejects an observed different incarnation rather than adopting it (identity conflict)", async () => {
      const session: TerminalSession = {
        id: "pane",
        workspaceId: "local-ws",
        cwd: "/repo",
        worktree: null,
        backendSessionId: "b-1",
        incarnation: "inc-expected-1",
        lifecycle: "working",
      };
      const list = vi.fn().mockResolvedValue([
        { sessionId: "b-1", running: true, incarnation: "inc-different-2", daemonEpoch: "epoch-1" },
      ]);
      const dispatch = vi.fn();
      const persist = vi.fn();

      await reconnectLocalSession("pane", {
        getSessions: () => ({ pane: session }),
        list,
        dispatch,
        persist,
      });

      expect(dispatch).not.toHaveBeenCalled();
      expect(persist).not.toHaveBeenCalled();
    });

    it("fences rebind when session backendId changes post-query or post-persist", async () => {
      let currentSession: TerminalSession = {
        id: "pane",
        workspaceId: "local-ws",
        cwd: "/repo",
        worktree: null,
        backendSessionId: "b-1",
        incarnation: "inc-1",
        lifecycle: "working",
      };
      const list = vi.fn().mockImplementation(async () => {
        currentSession = { ...currentSession, backendSessionId: "b-new-2" };
        return [{ sessionId: "b-1", running: true, incarnation: "inc-1" }];
      });
      const dispatch = vi.fn();
      const persist = vi.fn();

      await reconnectLocalSession("pane", {
        getSessions: () => ({ pane: currentSession }),
        list,
        dispatch,
        persist,
      });

      expect(dispatch).not.toHaveBeenCalled();
      expect(persist).not.toHaveBeenCalled();
    });

    it("does not fall back to openNewShell when session has historically retained null backendSessionId", async () => {
      const session: TerminalSession = {
        id: "pane",
        workspaceId: "local-ws",
        cwd: "/repo",
        worktree: null,
        backendSessionId: null,
        recoveryKey: "local:ws:b-old:inc-old",
        remoteConnectionState: "reconnecting",
        lifecycle: "working",
      };
      const dispatch = vi.fn();
      const openNewShell = vi.fn();

      await reconnectLocalSession("pane", {
        getSessions: () => ({ pane: session }),
        dispatch,
        openNewShell,
      });

      expect(openNewShell).not.toHaveBeenCalled();
      expect(dispatch).not.toHaveBeenCalled();
    });
  });
});

describe("canReplaceShellSession", () => {
  const pane = (over: Partial<TerminalSession> = {}): TerminalSession => ({
    id: "pane",
    workspaceId: "local-ws",
    cwd: "/repo",
    worktree: null,
    backendSessionId: "live-pty",
    lifecycle: "working",
    ...over,
  });

  it("hides the affordance for every shape the replacement guard would reject", () => {
    // A live backend on a local pane: reattach-only, so no replacement may be offered.
    expect(canReplaceShellSession(pane())).toBe(false);
    // Paired panes keep their backend proxy id while recovering or blocked.
    expect(canReplaceShellSession(pane({ workspaceId: "daemon:abc" }))).toBe(false);
    // SSH is reattach-only unless its backend is confirmed gone.
    expect(canReplaceShellSession(pane({ workspaceId: "ssh:host:project", lifecycle: "exited" }))).toBe(false);
    expect(canReplaceShellSession(null)).toBe(false);
    expect(canReplaceShellSession(undefined)).toBe(false);
  });

  it("offers the affordance for every shape the guard accepts", () => {
    // Already settled: confirmed exit, failed start, or a standby placeholder.
    expect(canReplaceShellSession(pane({ lifecycle: "exited" }))).toBe(true);
    expect(canReplaceShellSession(pane({ lifecycle: "failed" }))).toBe(true);
    expect(canReplaceShellSession(pane({ backendSessionId: null }))).toBe(true);
    expect(canReplaceShellSession(pane({ backendSessionId: "standby:pane" }))).toBe(true);
    // A local PTY stuck reconnecting is the escape the guard explicitly allows.
    expect(canReplaceShellSession(pane({ remoteConnectionState: "reconnecting" }))).toBe(true);
    // A confirmed-gone SSH backend may be respawned on its remote host.
    expect(
      canReplaceShellSession(pane({ workspaceId: "ssh:host:project", backendSessionId: "standby:pane" })),
    ).toBe(true);
  });

  it("hides the affordance on a paired pane whose project this machine has not registered", () => {
    // The pane is exited yet still holds its proxy backend id; with no project record there is no
    // host or project to spawn against, so the button could only paint `AGENT_RESUME_INVALID`.
    expect(
      canReplaceShellSession(pane({ workspaceId: PAIRED_WORKSPACE, lifecycle: "exited", backendSessionId: "proxy-live-id" })),
    ).toBe(false);
  });

  it("offers the affordance on a paired pane that still knows its host and project", () => {
    seedPairedProject();
    expect(
      canReplaceShellSession(pane({ workspaceId: PAIRED_WORKSPACE, lifecycle: "exited", backendSessionId: "proxy-live-id" })),
    ).toBe(true);
  });
});

describe("pane restart", () => {
  const local = (over: Partial<TerminalSession> = {}): TerminalSession => ({
    id: "pane", workspaceId: "local-ws", cwd: "/repo", worktree: null,
    backendSessionId: "old-pty", lifecycle: "running", ...over,
  });

  it("restarts a plain shell immediately, rebinding before closing the old backend", async () => {
    const session = local();
    const order: string[] = [];
    const spawn = vi.fn().mockImplementation(async () => {
      order.push("spawn");
      return { sessionId: "new-pty", session: { cwd: "/repo" }, daemonEpoch: "epoch-1" };
    });
    const close = vi.fn().mockImplementation(async () => { order.push("close"); });
    const dispatch = vi.fn().mockImplementation(() => { order.push("rebind"); });

    const result = await restartPaneSession("pane", { getSessions: () => ({ pane: session }), spawn, close, dispatch });

    expect(result.sessionId).toBe("new-pty");
    expect(order).toEqual(["spawn", "rebind", "close"]);
    expect(close).toHaveBeenCalledWith("old-pty");
    expect(dispatch).toHaveBeenCalledWith(expect.objectContaining({ type: "REBIND_SESSION_BACKEND", backendSessionId: "new-pty" }));
  });

  it.each<[string, RestartPaneOptions["startup"], string[]]>([
    ["after a new shell runs", null, ["spawn", "rebind", "close"]],
    ["before its conversation continues", { kind: "agentResume", agentType: "claude", providerSession: { key: "session_id", id: "talk" } }, ["close", "spawn", "rebind"]],
  ])("closes the stopped terminal of an SSH pane that is not bound to it %s", async (_when, startup, expected) => {
    const session = local({ workspaceId: "ssh:host:project", backendSessionId: null, lastBackendSessionId: "old-pty", lifecycle: "exited" });
    const order: string[] = [];
    const closeHeld = vi.fn(async () => { order.push("close"); throw { code: "TIMEOUT", message: "" }; });
    const spawn = vi.fn(async () => {
      order.push("spawn");
      return { sessionId: "new-pty", session: { cwd: "/srv" }, daemonEpoch: "1" } as never;
    });
    const result = await restartPaneSession("pane", {
      getSessions: () => ({ pane: session }), spawn, closeHeld, dispatch: () => { order.push("rebind"); },
    }, { startup });
    expect(result.sessionId).toBe("new-pty");
    expect(order).toEqual(expected);
    expect(closeHeld).toHaveBeenCalledWith(session, expect.any(Function), expect.any(Function));
  });

  it("keeps the stopped terminal of an SSH pane when no new shell started", async () => {
    const session = local({ workspaceId: "ssh:host:project", backendSessionId: null, lastBackendSessionId: "old-pty", lifecycle: "exited" });
    const closeHeld = vi.fn(async () => undefined);
    const spawn = vi.fn().mockRejectedValue({ code: "HOST_UNAVAILABLE", message: "" });
    await expect(restartPaneSession("pane", { getSessions: () => ({ pane: session }), spawn, closeHeld, dispatch: vi.fn() }))
      .rejects.toMatchObject({ code: "HOST_UNAVAILABLE" });
    expect(closeHeld).not.toHaveBeenCalled();
  });

  it("keeps the agent unless the caller asks for a plain shell", async () => {
    const session = local({ agentType: "omo" });
    const spawn = vi.fn().mockResolvedValue({ sessionId: "new-pty", session: { cwd: "/repo" }, daemonEpoch: "epoch-1" });
    const dispatch = vi.fn();

    await restartPaneSession("pane", { getSessions: () => ({ pane: session }), spawn, dispatch });
    expect(spawn.mock.calls[0][0].startup).toBeNull();
    expect(dispatch).toHaveBeenCalledWith(expect.objectContaining({ clearAgent: false }));

    dispatch.mockClear();
    await restartPaneSession("pane", { getSessions: () => ({ pane: session }), spawn, dispatch }, { clearAgent: true });
    expect(dispatch).toHaveBeenCalledWith(expect.objectContaining({ clearAgent: true }));
  });

  it("passes the resumed agent startup through to the new process", async () => {
    const session = local({ agentType: "omo" });
    const startup = { kind: "agent" } as never;
    const spawn = vi.fn().mockResolvedValue({ sessionId: "new-pty", session: { cwd: "/repo" }, daemonEpoch: "epoch-1" });

    await restartPaneSession("pane", { getSessions: () => ({ pane: session }), spawn, dispatch: vi.fn() }, { startup });

    expect(spawn.mock.calls[0][0]).toEqual(expect.objectContaining({ startup }));
  });

  it("retires the old owner before resuming the same pane's conversation", async () => {
    const session = local({ agentType: "omo" });
    const order: string[] = [];
    const spawn = vi.fn().mockImplementation(async () => {
      order.push("spawn");
      return { sessionId: "new-pty", session: { cwd: "/repo" }, daemonEpoch: "epoch-1" };
    });
    const close = vi.fn().mockImplementation(async () => { order.push("close"); });
    const dispatch = vi.fn().mockImplementation(() => { order.push("rebind"); });
    const startup = {
      kind: "agentResume" as const,
      agentType: "omo",
      providerSession: { key: "session_id" as const, id: "01a1c496-874e-7b60-b1e0-3f97e7436328" },
    };

    await restartPaneSession("pane", { getSessions: () => ({ pane: session }), spawn, close, dispatch }, { startup });

    // The daemon admits a resume only for a conversation nobody else owns, so the outgoing
    // process is ended first - and its close is not repeated once the rebind lands.
    expect(order).toEqual(["close", "spawn", "rebind"]);
    expect(close.mock.calls).toEqual([["old-pty"]]);
    expect(dispatch).toHaveBeenCalledWith(expect.objectContaining({ clearAgent: false }));
  });

  it("keeps the pane on its original process when the new shell fails to start", async () => {
    const session = local();
    const close = vi.fn();
    const spawn = vi.fn()
      .mockResolvedValueOnce({ sessionId: "half-pty", session: { cwd: "/repo" }, daemonEpoch: "epoch-1" })
      .mockResolvedValueOnce({ sessionId: "new-pty", session: { cwd: "/repo" }, daemonEpoch: "epoch-1" });

    // The rebind itself fails after the spawn succeeded.
    const result = await restartPaneSession("pane", {
      getSessions: () => ({ pane: session }),
      spawn,
      close,
      dispatch: () => { throw new Error("rebind rejected"); },
    }).catch((error: unknown) => error);

    expect(result).toBeInstanceOf(Error);
    expect(close).toHaveBeenCalledTimes(1);
    expect(close).toHaveBeenCalledWith("half-pty");
    expect(close).not.toHaveBeenCalledWith("old-pty");
  });

  it("shares one restart between concurrent callers", async () => {
    const session = local();
    let release: (() => void) | null = null;
    const gate = new Promise<void>((resolve) => { release = resolve; });
    const spawn = vi.fn().mockImplementation(async () => {
      await gate;
      return { sessionId: "new-pty", session: { cwd: "/repo" }, daemonEpoch: "epoch-1" };
    });

    const first = restartPaneSession("pane", { getSessions: () => ({ pane: session }), spawn, dispatch: vi.fn() });
    const second = restartPaneSession("pane", { getSessions: () => ({ pane: session }), spawn, dispatch: vi.fn() });
    release!();
    const [a, b] = await Promise.all([first, second]);

    expect(spawn).toHaveBeenCalledTimes(1);
    expect(a.sessionId).toBe("new-pty");
    expect(b.sessionId).toBe("new-pty");
  });
});
