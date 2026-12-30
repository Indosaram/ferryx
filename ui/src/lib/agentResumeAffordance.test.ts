import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { describe, expect, it } from "vitest";

import type { TerminalSession } from "./types";
import { MACHINE_SPAWN_ADMITTED_AGENTS } from "./agentResume";
import {
  collectResumableAgentPanes,
  getAgentReconnectAffordance,
  getContinuationAffordance,
  getInPlaceRestartStartup,
  resumableAgentPane,
  type AgentReconnectAffordance,
  type ResumableAgentPane,
} from "./agentResumeAffordance";
import { workspaceReducer, type WorkspaceState } from "../state/workspaceStore";
import { createLayoutState } from "../state/layout";

function createSession(overrides: Partial<TerminalSession> = {}): TerminalSession {
  return {
    id: "session-1",
    cwd: "/repo/workspace",
    worktreePath: "/repo/workspace",
    workspaceId: "ws-1",
    worktree: null,
    backendSessionId: null,
    lifecycle: "exited",
    agentType: "claude",
    agentSessionId: "claude-uuid-123",
    providerSession: { key: "session_id", id: "claude-uuid-123" },
    reconnectLifecycle: "idle",
    reconnectError: null,
    ...overrides,
  };
}

describe("agentResumeAffordance", () => {
describe("getAgentReconnectAffordance", () => {
  it("stops offering a resume the daemon refused as the hub's", () => {
    const refused = createSession({
      reconnectLifecycle: "failed",
      reconnectError: { code: "LAUNCH_PROFILE_HUB_ONLY", message: "this conversation belongs to the supervisor's hub; only the hub resumes it" },
    });
    expect(getAgentReconnectAffordance(refused)).toMatchObject({ status: "hub_only", canReconnect: false, canRetry: false });
    const other = createSession({ reconnectLifecycle: "failed", reconnectError: { code: "AGENT_RESUME_INVALID", message: "bad" } });
    expect(getAgentReconnectAffordance(other).canRetry).toBe(true);
  });

  it("does not advertise reconnect for argv-only agents without authoritative capture", () => {
    const session = createSession({
      agentType: "devin",
      providerSession: { key: "session_id", id: "devin-session" },
    });
    expect(getAgentReconnectAffordance(session)).toMatchObject({
      status: "unsupported",
      canReconnect: false,
      reason: expect.stringContaining("authoritative session capture"),
    });
  });

  it("returns enabled Reconnect for exited omp, grok, droid, cline and crush sessions with measured ids", () => {
    // Ids and argv from .omo-parity/facts: remote-omp.md, remote-grok.md, remote-droid.md, local-3.md,
    // remote-crush.md.
    const cases = [
      { agentType: "omp", id: "01a16270-e358-7635-88e4-1b2f84460057", argv: ["omp", "--resume", "01a16270-e358-7635-88e4-1b2f84460057"] },
      { agentType: "grok", id: "01a16274-a688-7e73-b6fc-434bc7781be4", argv: ["grok", "--resume", "01a16274-a688-7e73-b6fc-434bc7781be4"] },
      { agentType: "droid", id: "d08d895d-058f-4f86-aa21-48d7dbdcaa9f", argv: ["droid", "--resume", "d08d895d-058f-4f86-aa21-48d7dbdcaa9f"] },
      { agentType: "cline", id: "1792653340197_ys4yu", argv: ["cline", "--id", "1792653340197_ys4yu"] },
      { agentType: "crush", id: "7f7fbfa62dd136ec", argv: ["crush", "--session", "7f7fbfa62dd136ec"] },
    ];
    for (const { agentType, id, argv } of cases) {
      const session = createSession({
        id: `pane-term-${agentType}`,
        agentType,
        providerSession: { key: "session_id", id },
      });
      expect(getAgentReconnectAffordance(session)).toMatchObject({
        status: "idle",
        canReconnect: true,
        agentType,
        argv,
      });
    }
  });

  it("returns enabled Reconnect for an exited OpenCode session with authoritative capture", () => {
    const session = createSession({
      id: "pane-term-opencode",
      cwd: "/repo/workspace/sub",
      lifecycle: "exited",
      backendSessionId: null,
      agentType: "opencode",
      providerSession: { key: "session_id", id: "ses_f9d2d353affewnpwvJ0rOcNZls" },
    });
    expect(getAgentReconnectAffordance(session)).toMatchObject({
      status: "idle",
      canReconnect: true,
      agentType: "opencode",
      providerSession: { key: "session_id", id: "ses_f9d2d353affewnpwvJ0rOcNZls" },
      argv: ["opencode", "--session", "ses_f9d2d353affewnpwvJ0rOcNZls"],
    });
  });

  it("returns enabled Reconnect for an exited Pi session with authoritative capture", () => {
    const session = createSession({
      id: "pane-term-pi",
      cwd: "/repo/workspace/sub",
      lifecycle: "exited",
      backendSessionId: null,
      agentType: "pi",
      providerSession: {
        key: "session_id",
        id: "01a04339-8665-7cf7-864f-2b0dd9f6678c",
        transcriptPath: "/repo/.pi/agent/sessions/test.jsonl",
      },
    });
    expect(getAgentReconnectAffordance(session)).toMatchObject({
      status: "idle",
      canReconnect: true,
      agentType: "pi",
      providerSession: {
        key: "session_id",
        id: "01a04339-8665-7cf7-864f-2b0dd9f6678c",
        transcriptPath: "/repo/.pi/agent/sessions/test.jsonl",
      },
      argv: ["pi", "--session", "/repo/.pi/agent/sessions/test.jsonl"],
    });
  });

  it("returns enabled Reconnect and exact local session target for an exited Antigravity session", () => {
    const session = createSession({
      id: "pane-term-agy",
      cwd: "/repo/workspace/sub",
      lifecycle: "exited",
      backendSessionId: null,
      agentType: "antigravity",
      providerSession: { key: "session_id", id: "agy-session-abc" },
    });

    expect(getAgentReconnectAffordance(session)).toEqual({
      status: "idle",
      canReconnect: true,
      canRetry: false,
      isReconnecting: false,
      sessionId: "pane-term-agy",
      agentType: "antigravity",
      providerSession: { key: "session_id", id: "agy-session-abc" },
      reconnectLifecycle: "idle",
      error: null,
      reason: null,
      conflictingSessionId: null,
      argv: ["agy", "--conversation", "agy-session-abc"],
      cwd: "/repo/workspace/sub",
    });
  });
    it("returns enabled Reconnect and exact local session target for an exited Claude session", () => {
      const session = createSession({
        id: "pane-term-1",
        cwd: "/repo/workspace/sub",
        lifecycle: "exited",
        backendSessionId: null,
        agentType: "claude",
        providerSession: { key: "session_id", id: "claude-session-abc" },
      });

      expect(getAgentReconnectAffordance(session)).toEqual({
        status: "idle",
        canReconnect: true,
        canRetry: false,
        isReconnecting: false,
        sessionId: "pane-term-1",
        agentType: "claude",
        providerSession: { key: "session_id", id: "claude-session-abc" },
        reconnectLifecycle: "idle",
        error: null,
        reason: null,
        conflictingSessionId: null,
        argv: ["claude", "--resume", "claude-session-abc"],
        cwd: "/repo/workspace/sub",
      } satisfies AgentReconnectAffordance);
    });

    it("returns disabled action and conflict copy when same provider reference is active elsewhere", () => {
      const exited = createSession({ id: "sess-exited", providerSession: { key: "session_id", id: "shared-id" } });
      const live = createSession({
        id: "sess-live",
        lifecycle: "working",
        backendSessionId: "pty-1",
        providerSession: { key: "session_id", id: "shared-id" },
      });

      const affordance = getAgentReconnectAffordance(exited, [exited, live]);
      expect(affordance.status).toBe("conflict");
      expect(affordance.canReconnect).toBe(false);
      expect(affordance.conflictingSessionId).toBe("sess-live");
      expect(affordance.reason).toContain("already active in another pane");
    });

    it("returns conflict when another session is in-flight reconnecting for the same provider reference", () => {
      const sA = createSession({ id: "sess-a", agentType: "omo", providerSession: { key: "session_id", id: "omo-1" } });
      const sB = createSession({ id: "sess-b", reconnectLifecycle: "spawning", agentType: "omo", providerSession: { key: "session_id", id: "omo-1" } });

      const affordance = getAgentReconnectAffordance(sA, { [sA.id]: sA, [sB.id]: sB });
      expect(affordance.status).toBe("conflict");
      expect(affordance.canReconnect).toBe(false);
      expect(affordance.conflictingSessionId).toBe("sess-b");
    });

    it("returns reconnecting status with disabled action during in-flight lifecycle phases", () => {
      for (const phase of ["validating", "spawning", "binding"] as const) {
        const session = createSession({ reconnectLifecycle: phase });
        const affordance = getAgentReconnectAffordance(session);
        expect(affordance.status).toBe("reconnecting");
        expect(affordance.isReconnecting).toBe(true);
        expect(affordance.canReconnect).toBe(false);
        expect(affordance.reconnectLifecycle).toBe(phase);
      }
    });

    it("returns failed status with retryable state and structured error", () => {
      const session = createSession({
        reconnectLifecycle: "failed",
        reconnectError: { code: "SPAWN_FAILED", message: "Daemon spawn failed" },
      });

      const affordance = getAgentReconnectAffordance(session);
      expect(affordance.status).toBe("failed");
      expect(affordance.canReconnect).toBe(true);
      expect(affordance.canRetry).toBe(true);
      expect(affordance.isReconnecting).toBe(false);
      expect(affordance.error).toEqual({ code: "SPAWN_FAILED", message: "Daemon spawn failed" });
      expect(affordance.reason).toBe("Daemon spawn failed");
    });

    it("returns missing_reference for missing, empty, or invalid provider references", () => {
      const missing = createSession({ agentSessionId: null, providerSession: null });
      const empty = createSession({ agentSessionId: "", providerSession: null });
      const invalid = createSession({ agentSessionId: "--flag", providerSession: null });

      expect(getAgentReconnectAffordance(missing).status).toBe("missing_reference");
      expect(getAgentReconnectAffordance(empty).status).toBe("missing_reference");
      expect(getAgentReconnectAffordance(invalid).status).toBe("missing_reference");
    });

    it("returns unsupported for agents that do not support session resume", () => {
      const session = createSession({ agentType: "unknown-custom-bot" });
      const affordance = getAgentReconnectAffordance(session);
      expect(affordance.status).toBe("unsupported");
      expect(affordance.canReconnect).toBe(false);
      expect(affordance.reason).toContain("does not support session resume");
    });

    it("treats a standby backend as process-absent and reconnectable", () => {
      const standby = createSession({ backendSessionId: "standby:session-1", lifecycle: "exited" });
      expect(getAgentReconnectAffordance(standby)).toMatchObject({ status: "idle", canReconnect: true });
    });
    it("returns none for plain terminal sessions without agentType or live sessions", () => {
      const plain = createSession({ agentType: null, agentSessionId: null, providerSession: null });
      const live = createSession({ lifecycle: "working", backendSessionId: "pty-1" });
      expect(getAgentReconnectAffordance(plain).status).toBe("none");
      expect(getAgentReconnectAffordance(live).status).toBe("none");
    });
  });

  describe("resumableAgentPane", () => {
    it("yields ResumableAgentPane with normalized providerSession and argv", () => {
      const session = createSession({
        id: "pane-term-1",
        cwd: "/repo/workspace/sub",
        lifecycle: "exited",
        backendSessionId: null,
        agentType: "claude",
        providerSession: { key: "session_id", id: "claude-session-abc" },
      });

      expect(resumableAgentPane(session)).toEqual({
        sessionId: "pane-term-1",
        agentType: "claude",
        agentSessionId: "claude-session-abc",
        providerSession: { key: "session_id", id: "claude-session-abc" },
        cwd: "/repo/workspace/sub",
        argv: ["claude", "--resume", "claude-session-abc"],
      } satisfies ResumableAgentPane);
    });

    it("yields null when session is live or in-flight reconnecting", () => {
      expect(resumableAgentPane(createSession({ lifecycle: "working", backendSessionId: "pty-9" }))).toBeNull();
      expect(resumableAgentPane(createSession({ reconnectLifecycle: "spawning" }))).toBeNull();
    });

    it("yields null when a duplicate active claim exists in allSessions", () => {
      const exited = createSession({ id: "sess-1", providerSession: { key: "session_id", id: "shared-1" } });
      const live = createSession({ id: "sess-2", lifecycle: "working", backendSessionId: "pty-2", providerSession: { key: "session_id", id: "shared-1" } });
      expect(resumableAgentPane(exited, [exited, live])).toBeNull();
    });

    it("collects resumable panes and skips conflicts", () => {
      const sessions: Record<string, TerminalSession> = {
        "sess-exited": createSession({ id: "sess-exited", providerSession: { key: "session_id", id: "claude-1" } }),
        "sess-conflict-exited": createSession({ id: "sess-conflict-exited", providerSession: { key: "session_id", id: "shared" } }),
        "sess-conflict-live": createSession({ id: "sess-conflict-live", lifecycle: "working", backendSessionId: "pty-1", providerSession: { key: "session_id", id: "shared" } }),
        "sess-plain": createSession({ id: "sess-plain", agentType: null, providerSession: null }),
      };

      const results = collectResumableAgentPanes(sessions);
      expect(results).toHaveLength(1);
      expect(results[0]?.sessionId).toBe("sess-exited");
    });
  });

  describe("workspaceReducer reconnect actions", () => {
    function createInitialWorkspace(session: TerminalSession): WorkspaceState {
      return { worktrees: [], activeWorktreePath: null, sessions: { [session.id]: session }, layout: createLayoutState() };
    }

    it("allows reconnect after a live backend reports exit without losing the provider reference", () => {
      // Given: a running agent owns a live PTY and its own resumable conversation.
      const initial = createSession({
        lifecycle: "running", backendSessionId: "pty-running",
        incarnation: "incarnation-running", daemonEpoch: "epoch-running",
      });

      // When: that PTY exits.
      const next = workspaceReducer(createInitialWorkspace(initial), {
        type: "SESSION_LIFECYCLE",
        backendSessionId: "pty-running",
        lifecycle: "exited",
        incarnation: "incarnation-running",
        daemonEpoch: "epoch-running",
      });
      const exited = next.sessions[initial.id];

      // Then: historical identity is retained, but does not prevent reconnecting.
      expect(exited.backendSessionId).toBeNull();
      expect(exited.providerSession).toEqual(initial.providerSession);
      expect(getAgentReconnectAffordance(exited, next.sessions)).toMatchObject({
        canReconnect: true,
        providerSession: initial.providerSession,
      });
    });

    it("ignores an old backend exit after the pane has rebound to a new backend", () => {
      // Given: the same pane already resumed on a replacement PTY.
      const initial = createSession({ lifecycle: "running", backendSessionId: "pty-old" });
      const rebound = workspaceReducer(createInitialWorkspace(initial), {
        type: "REBIND_SESSION_BACKEND",
        sessionId: initial.id,
        backendSessionId: "pty-new",
      });

      // When: a delayed exit from the old PTY arrives.
      const next = workspaceReducer(rebound, {
        type: "SESSION_LIFECYCLE",
        backendSessionId: "pty-old",
        lifecycle: "exited",
      });

      // Then: the new live binding is untouched.
      expect(next.sessions[initial.id]).toBe(rebound.sessions[initial.id]);
      expect(next.sessions[initial.id].backendSessionId).toBe("pty-new");
      expect(next.sessions[initial.id].lifecycle).toBe("running");
    });

    it("SET_RECONNECT_LIFECYCLE updates transient state while keeping exited lifecycle and null backend", () => {
      const initial = createSession({ id: "sess-rec" });
      const state = createInitialWorkspace(initial);

      const spawningState = workspaceReducer(state, { type: "SET_RECONNECT_LIFECYCLE", sessionId: "sess-rec", lifecycle: "spawning" });
      expect(spawningState.sessions["sess-rec"]?.reconnectLifecycle).toBe("spawning");
      expect(spawningState.sessions["sess-rec"]?.lifecycle).toBe("exited");
      expect(spawningState.sessions["sess-rec"]?.backendSessionId).toBeNull();

      const failedState = workspaceReducer(spawningState, {
        type: "SET_RECONNECT_LIFECYCLE",
        sessionId: "sess-rec",
        lifecycle: "failed",
        error: { code: "AGENT_SESSION_CONFLICT", message: "Session claimed elsewhere" },
      });
      expect(failedState.sessions["sess-rec"]?.reconnectLifecycle).toBe("failed");
      expect(failedState.sessions["sess-rec"]?.reconnectError).toEqual({ code: "AGENT_SESSION_CONFLICT", message: "Session claimed elsewhere" });
      expect(failedState.sessions["sess-rec"]?.lifecycle).toBe("exited");
    });

    it("REBIND_SESSION_BACKEND clears reconnectLifecycle and error on successful rebind", () => {
      const initial = createSession({ id: "sess-rebind", reconnectLifecycle: "binding", reconnectError: { code: "ERR", message: "err" } });
      const reboundState = workspaceReducer(createInitialWorkspace(initial), {
        type: "REBIND_SESSION_BACKEND",
        sessionId: "sess-rebind",
        backendSessionId: "pty-new-123",
        cwd: "/repo/workspace/rebound",
      });

      const session = reboundState.sessions["sess-rebind"];
      expect(session?.backendSessionId).toBe("pty-new-123");
      expect(session?.lifecycle).toBe("running");
      expect(session?.reconnectLifecycle).toBe("idle");
      expect(session?.reconnectError).toBeNull();
      expect(session?.cwd).toBe("/repo/workspace/rebound");
    });
  });
});

describe("continuation affordance", () => {
  function reason(session: TerminalSession, mode: "fork" | "resume", context?: Parameters<typeof getContinuationAffordance>[1]) {
    return getContinuationAffordance(session, context).modes.find((offer) => offer.mode === mode)?.reason ?? null;
  }

  it("offers fork and resume for an exited Claude or Codex pane and resume only for other verified builders", () => {
    const claude = createSession({ lifecycle: "exited", agentType: "claude" });
    expect(getContinuationAffordance(claude).availableModes).toEqual(["fork", "resume"]);
    const codex = createSession({ lifecycle: "exited", agentType: "codex", providerSession: { key: "session_id", id: "codex-1" } });
    expect(getContinuationAffordance(codex).availableModes).toEqual(["fork", "resume"]);
    const grok = createSession({ lifecycle: "exited", agentType: "grok", providerSession: { key: "session_id", id: "grok-1" } });
    expect(getContinuationAffordance(grok).availableModes).toEqual(["resume"]);
    expect(reason(grok, "fork")).toBe("providerUnsupported");
    expect(reason(createSession({ agentType: "aider", providerSession: { key: "session_id", id: "nope" } }), "resume")).toBe("providerUnsupported");
    expect(getContinuationAffordance(claude).startup("fork")).toEqual({
      kind: "agentContinue",
      agentType: "claude",
      providerSession: { key: "session_id", id: "claude-uuid-123" },
      mode: "fork",
    });
    expect(getContinuationAffordance(claude)).not.toHaveProperty("stop");
  });

  it("names each unavailable reason and never offers a stop", () => {
    const working = createSession({ lifecycle: "working", backendSessionId: "pty-live" });
    expect(reason(working, "fork")).toBe("sourceWorking");
    expect(reason(working, "resume")).toBe("sourceWorking");
    expect(reason(createSession({ lifecycle: "starting" }), "fork", { activityState: "working" })).toBe("sourceWorking");

    const idle = createSession({ lifecycle: "running", backendSessionId: "pty-idle" });
    expect(reason(idle, "resume")).toBe("liveClaim");
    expect(reason(idle, "fork")).toBeNull();

    const source = createSession({ id: "source", lifecycle: "exited" });
    const liveOther = createSession({
      id: "other",
      lifecycle: "running",
      backendSessionId: "pty-other",
      providerSession: source.providerSession,
    });
    expect(reason(source, "resume", { sessions: [source, liveOther] })).toBe("liveClaim");
    expect(reason(source, "fork", { sessions: [source, { ...liveOther, lifecycle: "working" }] })).toBe("liveClaim");

    expect(reason(createSession({ providerSession: null, agentSessionId: null }), "resume")).toBe("missingNativeHistory");
    expect(reason(createSession(), "fork", { nativeHistory: false })).toBe("missingNativeHistory");
    expect(reason(createSession({ agentType: "pi", providerSession: { key: "session_id", id: "pi-1" } }), "resume")).toBe("missingNativeHistory");

    const remote = createSession({ workspaceId: "ssh:host-1", lifecycle: "exited" });
    expect(reason(remote, "fork")).toBe("remoteCapabilityAbsent");
    expect(reason(remote, "resume", { terminalContinueV1: false })).toBe("remoteCapabilityAbsent");
    expect(getContinuationAffordance(remote, { terminalContinueV1: true }).availableModes).toEqual(["fork", "resume"]);
  });
});

describe("in-place restart startup", () => {
  it("resumes a live agent pane's own conversation, where opening a second pane is refused", () => {
    const live = createSession({ lifecycle: "running", backendSessionId: "pty-live" });

    // A second pane cannot take a conversation that a live pane still owns.
    expect(getContinuationAffordance(live).availableModes).toEqual(["fork"]);
    // Replacing that very pane's process is that owner handing the conversation over.
    expect(getInPlaceRestartStartup(live)).toEqual({
      kind: "agentResume",
      agentType: "claude",
      providerSession: { key: "session_id", id: "claude-uuid-123" },
    });
    expect(getInPlaceRestartStartup(createSession({ lifecycle: "exited", backendSessionId: null }))).not.toBeNull();
  });

  it("stays unavailable without a provider reference or a resume builder", () => {
    expect(getInPlaceRestartStartup(createSession({ providerSession: null, agentSessionId: null }))).toBeNull();
    expect(getInPlaceRestartStartup(createSession({ agentType: "aider" }))).toBeNull();
    expect(getInPlaceRestartStartup(createSession({ agentType: null }))).toBeNull();
  });

  it("offers the same resume on an SSH pane, whose remote daemon builds the argv", () => {
    const live = createSession({
      workspaceId: "ssh:host-1",
      lifecycle: "running",
      backendSessionId: "pty-remote-live",
    });
    expect(getInPlaceRestartStartup(live)).toEqual({
      kind: "agentResume",
      agentType: "claude",
      providerSession: { key: "session_id", id: "claude-uuid-123" },
    });
  });

  it("offers the same resume on a paired pane, forwarding the session the host published", () => {
    const live = createSession({
      workspaceId: "daemon:9f2c",
      lifecycle: "running",
      backendSessionId: "daemon-session:9f2c",
    });
    expect(getInPlaceRestartStartup(live)).toEqual({
      kind: "agentResume",
      agentType: "claude",
      providerSession: { key: "session_id", id: "claude-uuid-123" },
    });
  });

  it("offers omo a paired resume, the pane shape that prompted this", () => {
    // omo publishes a provider session whose launcher is `mhc`; the dialog must offer the resume
    // instead of the destructive-only plain shell.
    const live = createSession({
      workspaceId: "daemon:9f2c",
      agentType: "omo",
      providerSession: { key: "session_id", id: "omo-session-abc", launcher: "mhc" },
    });
    expect(getInPlaceRestartStartup(live)).toEqual({
      kind: "agentResume",
      agentType: "omo",
      providerSession: { key: "session_id", id: "omo-session-abc", launcher: "mhc" },
    });
  });

  it("offers paired in-place resume for antigravity and opencode now that their stores prove cwd", () => {
    expect(getInPlaceRestartStartup(createSession({
      workspaceId: "daemon:9f2c",
      agentType: "antigravity",
      providerSession: { key: "session_id", id: "76a07aec-16fc-4700-9d83-0726bad9de7f" },
    }))).toEqual({
      kind: "agentResume",
      agentType: "antigravity",
      providerSession: { key: "session_id", id: "76a07aec-16fc-4700-9d83-0726bad9de7f" },
    });
    expect(getInPlaceRestartStartup(createSession({
      workspaceId: "daemon:9f2c",
      agentType: "opencode",
      providerSession: { key: "session_id", id: "ses_1234567890abcdef" },
    }))).toEqual({
      kind: "agentResume",
      agentType: "opencode",
      providerSession: { key: "session_id", id: "ses_1234567890abcdef" },
    });
  });

  it("refuses a paired resume for a family its host will not spawn", () => {
    // The paired spawn closes the live backend first, so a resume the host rejects would destroy
    // the conversation it was meant to keep. Host admission mirrors this list from Rust.
    expect(getInPlaceRestartStartup(createSession({
      workspaceId: "daemon:9f2c",
      agentType: "copilot",
      providerSession: { key: "session_id", id: "copilot-uuid-123" },
    }))).toBeNull();
    // pi resumes locally and over SSH from its transcript path, which a paired host does not
    // accept in a remote spawn request.
    expect(getInPlaceRestartStartup(createSession({
      workspaceId: "daemon:9f2c",
      agentType: "pi",
      providerSession: { key: "session_id", id: "pi-uuid-123", transcriptPath: "/repo/.pi/sessions/a.jsonl" },
    }))).toBeNull();
    // The same families still resume locally and over SSH, which never consult machine admission.
    for (const agentType of ["copilot", "opencode", "antigravity"] as const) {
      const legacy = { agentSessionId: `${agentType}-session`, providerSession: null };
      expect(getInPlaceRestartStartup(createSession({ agentType, ...legacy }))).not.toBeNull();
      expect(getInPlaceRestartStartup(createSession({ workspaceId: "ssh:host-1", agentType, ...legacy }))).not.toBeNull();
    }
  });
});

describe("machine spawn admission mirror", () => {
  it("matches the host's admitted families minus its no-cwd-proof families", () => {
    // A drift here re-opens the destructive gap: the UI would offer a paired resume the host
    // rejects after the old backend is already closed.
    const rust = readFileSync(
      resolve(process.cwd(), "../crates/ferryx-terminal-runtime/src/resume_cwd.rs"),
      "utf8",
    );
    const list = (name: string): string[] => {
      const declared = new RegExp(`${name}\\s*:\\s*[^=]+=\\s*&?\\[([^\\]]*)\\]`).exec(rust);
      expect(declared, `${name} not found in resume_cwd.rs`).not.toBeNull();
      const agents = [...declared![1].matchAll(/"([^"]+)"/g)].map((m) => m[1]).sort();
      expect(agents.length).toBeGreaterThan(0);
      return agents;
    };
    const admitted = list("MACHINE_RESUME_AGENTS");
    const refused = list("MACHINE_RESUME_NO_CWD_PROOF");
    const hostSpawns = admitted.filter((agent) => !refused.includes(agent));

    expect([...MACHINE_SPAWN_ADMITTED_AGENTS].sort()).toEqual(hostSpawns);
    // The two lists are a real subtraction, not a copy of one another.
    expect(refused.every((agent) => admitted.includes(agent))).toBe(true);
    expect(hostSpawns.length).toBeLessThan(admitted.length);
  });
});
