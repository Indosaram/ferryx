import { beforeEach, describe, expect, it, vi } from "vitest";
import { remoteHostStore } from "../state/remoteHostStore";
import { withAgentConflictAdoption } from "./agentConflictAdoption";
import { reconnectAgentSession } from "./agentReconnect";
import { setEffectiveProjects } from "./effectiveProjects";
import type { RegisteredProject, TerminalSession } from "./types";

const HOST = "https://relay.example.com/host/host-a";
const WORKSPACE = `daemon:${"c".repeat(64)}`;
const PROXY = `daemon-session:${"a".repeat(64)}`;
const conflict = { code: "AGENT_SESSION_CONFLICT", message: "conflict", details: { existingSessionId: "owner-live" } };
const row = { target: { machineId: "host-a", daemonEpoch: "7", sessionId: "owner-live" }, workspaceId: "remote-project",
  worktree: null, cwd: "/srv/repo/sub", cols: 100, rows: 30, running: true };

const mocks = vi.hoisted(() => ({ sessions: vi.fn(), reattach: vi.fn(), describe: vi.fn() }));

vi.mock("./tauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./tauri")>()),
  pairedTerminalReattach: mocks.reattach,
  describeTerminal: mocks.describe,
}));
vi.mock("./pairedDaemonProject", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./pairedDaemonProject")>()),
  createPairedDaemonProjectAdapter: (context: unknown) => ({ context, sessions: mocks.sessions }),
}));

function pane(overrides: Partial<TerminalSession> = {}): TerminalSession {
  return { id: "pane", workspaceId: WORKSPACE, worktree: null, cwd: "/srv/repo", backendSessionId: null, lifecycle: "exited",
    agentType: "claude", providerSession: { key: "session_id", id: "conversation" }, reconnectLifecycle: "idle",
    reconnectRequestId: "request", ...overrides };
}

function reconnect(sessions: TerminalSession[], attach = vi.fn(async () => undefined)) {
  const dispatch = vi.fn(), close = vi.fn(async () => undefined);
  const result = reconnectAgentSession("pane", withAgentConflictAdoption({
    getSessions: () => Object.fromEntries(sessions.map((session) => [session.id, session])),
    dispatch, close, attach, spawn: async () => { throw conflict; }, inSharedLayout: async () => false,
  }));
  return { result, dispatch, close };
}

describe("conflict on a paired machine", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    remoteHostStore.reset();
    remoteHostStore.setState((state) => ({ ...state, nativeStatus: "ready", hosts: { [HOST]: {
      hostId: HOST, name: "host-a", address: "https://relay.example.com", transport: "relay", authStatus: "paired",
      online: true, machineId: "host-a", generation: "3", grantScope: "machine",
    } } }));
    setEffectiveProjects([{ workspaceId: WORKSPACE, repoRoot: "/srv/repo", target: { kind: "pairedDaemon", hostId: HOST },
      remoteWorkspaceId: "remote-project" } as unknown as RegisteredProject]);
    mocks.sessions.mockResolvedValue({ sessions: [row], completeness: "complete" });
    mocks.reattach.mockResolvedValue(PROXY);
    // This computer's daemon knows the proxy only, never the owner's own id.
    mocks.describe.mockImplementation(async (id: string) => {
      if (id !== PROXY) throw { code: "SESSION_NOT_FOUND", message: "unknown session" };
      return { sessionId: PROXY, workspaceId: null, cols: 80, rows: 24, running: false, incarnation: "proxy-incarnation" };
    });
  });

  it("binds the pane to a proxy of the owner's live session", async () => {
    const { result, dispatch } = reconnect([pane()]);

    await expect(result).resolves.toMatchObject({ sessionId: PROXY, daemonEpoch: "7" });

    expect(mocks.sessions).toHaveBeenCalledWith("remote-project");
    expect(mocks.reattach).toHaveBeenCalledWith({ hostId: HOST, generation: "3", target: row.target });
    expect(dispatch).toHaveBeenLastCalledWith(expect.objectContaining({ type: "REBIND_SESSION_BACKEND", backendSessionId: PROXY,
      daemonEpoch: "7", incarnation: "proxy-incarnation", cwd: "/srv/repo/sub" }));
  });

  it.each([
    ["the owner's id", { ownerSessionId: "owner-live", backendSessionId: "daemon-session:older" }],
    ["its proxy", { backendSessionId: PROXY }],
  ])("points to the pane that already shows the session, known by %s", async (_how, shown) => {
    const { result } = reconnect([pane(), pane({ id: "other", providerSession: null, reconnectRequestId: null, lifecycle: "running", ...shown })]);

    await expect(result).rejects.toMatchObject({ code: "AGENT_SESSION_CONFLICT",
      message: expect.stringContaining("already open in another terminal") });
  });

  it("adopts the session the pane itself showed before", async () => {
    const { result } = reconnect([pane({ ownerSessionId: "owner-live", backendSessionId: PROXY })]);

    await expect(result).resolves.toMatchObject({ sessionId: PROXY });
  });

  it.each([
    ["does not list it", []],
    ["has no process for it", [{ ...row, running: false }]],
  ])("keeps the conflict when the owner %s", async (_case, sessions) => {
    mocks.sessions.mockResolvedValue({ sessions, completeness: "complete" });

    await expect(reconnect([pane()]).result).rejects.toMatchObject(conflict);
    expect(mocks.reattach).not.toHaveBeenCalled();
  });

  it("leaves the owner's session running when attaching to it fails", async () => {
    const { result, close } = reconnect([pane()], vi.fn(async () => { throw { code: "IO_ERROR", message: "lost" }; }));

    await expect(result).rejects.toMatchObject({ code: "IO_ERROR" });
    expect(close).not.toHaveBeenCalled();
  });
});
