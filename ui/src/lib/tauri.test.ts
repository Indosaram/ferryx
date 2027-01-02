import { beforeEach, describe, expect, it, vi } from "vitest";

const core = vi.hoisted(() => ({
  invoke: vi.fn(),
  isTauri: vi.fn(() => true),
}));

const events = vi.hoisted(() => ({
  listen: vi.fn(),
}));

vi.mock("@tauri-apps/api/core", () => core);
vi.mock("@tauri-apps/api/event", () => events);

import {
  attachTerminal,
  deliverToAgent,
  getAttentionSnapshot,
  observeAttention,
  dispatchAttentionAction,
  submitLocalAttention,
  markAttentionNavigationReady,
  getNotificationSettings,
  setNotificationSettings,
  getNotificationDiagnostics,
  probeNotificationDelivery,
  createWorktree,
  deleteWorktree,
  deleteWorktreeDestructive,
  getInitialProject,
  getTerminalPreferences,
  setTerminalAppearance,
  getWorktreeStatus,
  listProjectRefs,
  previewGitHubIssue,
  previewTrackerIssue,
  listTerminalInventory,
  listTerminalSessions,
  onNativeTerminalScrollbar,
  onNativeTerminalBell,
  onWindowSessionsOrphaned,
  onWindowSessionsAdopt,
  parseWindowSessionsAdopt,
  takePendingWindowAdoptions,
  moveSessionsToWindow,
  setNativeTerminalScrollbarOverlay,
  setNativeTerminalAttentionFrame,
  setNativeTerminalDomOverlayInput,
  scrollNativeTerminal,
  scrollNativeTerminalViewport,
  onNativeTerminalCopyOrInterrupt,
  onNewTerminalTabMenu,
  onNewWindowMenu,
  onCloseTabMenu,
  listWorktrees,
  listExternalWorktrees,
  startWorktreeDiskScan,
  cancelWorktreeDiskScan,
  getWorktreeDiskScanResult,
  onWorktreeDiskScanProgress,
  onWorkspaceLayoutChanged,
  onSupervisorPanelEvent,
  previewWorktreeDelete,
  registerProject,
  signalTerminal,
  spawnTerminal,
  spawnTerminalDetailed,
  spawnTerminalSplitOperation,
  saveSession,
  publishFocusedTerminal,
  onRemoteSelectionRequested,
  toIpcError,
  getTerminalRemoteStatus,
  retryTerminalRemoteSession,
  writeTerminalRemote,
  resizeTerminalRemote,
  onTerminalRemoteStatus,
  closeTerminal,
  describeRejection,
  getAccountEnrollmentStatus,
  enrollThisMachine,
  openNewWindow,
  type AccountEnrollmentStatus,
  undoSupervisorAction,
  supervisorAnswer,
  startSupervisor,
  enableAgentControlOwner,
  replacementSessionId,
} from "./tauri";
import { registerDurableNativeBinding, resetNativeTerminalLifecycleForTest } from "./nativeTerminalLifecycle";

describe("closeTerminal", () => {
  const tuple = {
    backendSessionId: "backend-lost", daemonEpoch: "7", frontendSessionId: "front",
    paneIdentity: "front", bindingKey: "binding", attemptGeneration: 1,
  };
  beforeEach(() => {
    core.invoke.mockReset();
    core.isTauri.mockReturnValue(true);
    resetNativeTerminalLifecycleForTest();
    registerDurableNativeBinding(tuple);
  });

  it("still closes the PTY when the native surface is already detached", async () => {
    core.invoke
      .mockRejectedValueOnce({ code: "SESSION_NOT_FOUND", message: "Session detached", details: {} })
      .mockResolvedValueOnce(undefined);
    await closeTerminal("backend-lost");
    expect(core.invoke.mock.calls.map(([command]) => command)).toEqual(["cmd_native_terminal_close", "cmd_terminal_close"]);
  });

  it("propagates other native close failures without closing the PTY", async () => {
    core.invoke.mockRejectedValueOnce({ code: "INTERNAL_ERROR", message: "boom", details: {} });
    await expect(closeTerminal("backend-lost")).rejects.toMatchObject({ code: "INTERNAL_ERROR" });
    expect(core.invoke.mock.calls.map(([command]) => command)).toEqual(["cmd_native_terminal_close"]);
  });
});

describe("describeRejection", () => {
  it("serializes structured rejection objects as JSON", () => {
    expect(describeRejection({ code: "PAIRED_PROXY_MISSING", message: "gone", details: { sessionId: "s1" } })).toBe(
      '{"code":"PAIRED_PROXY_MISSING","message":"gone","details":{"sessionId":"s1"}}',
    );
  });

  it("formats Error rejections as name and message", () => {
    expect(describeRejection(new TypeError("probe failed"))).toBe("TypeError: probe failed");
  });

  it("falls back to String for circular and undefined reasons", () => {
    const circular: Record<string, unknown> = {};
    circular.self = circular;
    expect(describeRejection(circular)).toBe("[object Object]");
    expect(describeRejection(undefined)).toBe("undefined");
  });
});

describe("Tauri IPC wrapper contract", () => {
  it("propagates save failure without issuing any terminal close", async () => {
    const error = { code: "INTERNAL_ERROR", message: "disk full", details: {} };
    core.invoke.mockRejectedValueOnce(error);
    await expect(saveSession({ version: 3, timestamp: 0, activeWorkspaceId: "default", workspaces: {} })).rejects.toMatchObject({
      code: "INTERNAL_ERROR", message: "disk full",
      details: { command: "cmd_session_save", raw: JSON.stringify(error) },
    });
    expect(core.invoke.mock.calls.map(([command]) => command)).toEqual(["cmd_session_save"]);
  });
  it("preserves reliable prepare and attach attempt identity without changing legacy payloads", async () => {
    core.invoke.mockResolvedValue({});
    const identity = { requestId: "27be1fd6-7182-4fba-b42c-27c0288fb460", originEpoch: "7", expiresAtUnixMs: 600_000 };
    const request = { action: "status" as const, identity, remainingMs: 900 };
    await spawnTerminalSplitOperation(request);
    expect(core.invoke).toHaveBeenLastCalledWith("cmd_terminal_spawn_operation", { request });
    const splitAttempt = { identity, frontendSessionId: "front", generation: 2, remainingMs: 800 };
    await attachTerminal("back", null, splitAttempt);
    expect(core.invoke).toHaveBeenLastCalledWith("cmd_terminal_attach", { sessionId: "back", afterSequence: null, splitAttempt });
  });
  it("routes remote status, retry and generation-fenced control without remapping arguments", async () => {
    core.invoke.mockResolvedValue({ type: "retryRemoteSessionOk" });
    await getTerminalRemoteStatus("stable");
    await retryTerminalRemoteSession("stable");
    await writeTerminalRemote({ sessionId: "stable", generation: 7, data: "input" });
    await resizeTerminalRemote({ sessionId: "stable", generation: 7, cols: 80, rows: 24 });
    expect(core.invoke.mock.calls).toEqual([
      ["cmd_terminal_remote_status", { sessionId: "stable" }],
      ["cmd_terminal_remote_retry", { sessionId: "stable" }],
      ["cmd_terminal_remote_write", { sessionId: "stable", generation: 7, data: "input" }],
      ["cmd_terminal_remote_resize", { sessionId: "stable", generation: 7, cols: 80, rows: 24 }],
    ]);
    const handler = vi.fn();
    await onTerminalRemoteStatus(handler);
    expect(events.listen.mock.calls[0][0]).toBe("terminal_remote_status");
    events.listen.mock.calls[0][1]({ payload: { sessionId: "stable", state: "reconnecting" } });
    expect(handler).toHaveBeenCalledWith({ sessionId: "stable", state: "reconnecting" });
  });
  it("parses the backend window_sessions_orphaned payload ({ label, sessionIds })", async () => {
    events.listen.mockResolvedValueOnce(vi.fn());
    const handler = vi.fn();
    await onWindowSessionsOrphaned(handler);
    expect(events.listen.mock.calls[0][0]).toBe("window_sessions_orphaned");
    const deliver = events.listen.mock.calls[0][1];
    deliver({ payload: { label: "ws-abc", sessionIds: ["s-1", "", 7, "s-2"] } });
    deliver({ payload: { fromLabel: "ws-abc", sessionIds: ["s-1"] } });
    deliver({ payload: null });
    expect(handler.mock.calls).toEqual([[{ fromLabel: "ws-abc", sessionIds: ["s-1", "s-2"] }]]);
  });
  it("scopes owner-routed listeners to this window so another window's emit_to never reaches it", async () => {
    // A plain listen() targets Any, and Tauri hands every emit_to(label) to Any listeners in all
    // webviews: a bell routed to window 2 was also notified by main.
    const scope = globalThis as { __TAURI_INTERNALS__?: unknown };
    const hadInternals = "__TAURI_INTERNALS__" in scope;
    scope.__TAURI_INTERNALS__ = {};
    window.history.replaceState(null, "", "/?window=ws-abc");
    try {
      events.listen.mockReset();
      events.listen.mockResolvedValue(vi.fn());
      await onNativeTerminalBell(vi.fn());
      await onWindowSessionsOrphaned(vi.fn());
      await onWindowSessionsAdopt(vi.fn());
      expect(events.listen.mock.calls.map((call) => [call[0], call[2]])).toEqual([
        ["native_terminal_bell", { target: "ws-abc" }],
        ["window_sessions_orphaned", { target: "ws-abc" }],
        ["window_sessions_adopt", { target: "ws-abc" }],
      ]);
      window.history.replaceState(null, "", "/");
      events.listen.mockClear();
      await onNativeTerminalBell(vi.fn());
      expect(events.listen.mock.calls[0][2]).toEqual({ target: "main" });
    } finally {
      window.history.replaceState(null, "", "/");
      if (!hadInternals) delete scope.__TAURI_INTERNALS__;
    }
  });
  // The exact JSON the Rust test `apply_move` asserts for WindowSessionsAdoptPayload.
  const RUST_ADOPT_PAYLOAD = {
    backendSessionIds: ["s1"],
    activate: true,
    workspaceId: "w1",
    attemptGenerations: { s1: 4 },
  };
  it("parses the backend window_sessions_adopt payload field names (camelCase serde)", () => {
    expect(parseWindowSessionsAdopt(RUST_ADOPT_PAYLOAD)).toEqual({
      backendSessionIds: ["s1"],
      activate: true,
      workspaceId: "w1",
      attemptGenerations: { s1: 4 },
    });
    // The backend omits workspaceId and attemptGenerations when empty.
    expect(parseWindowSessionsAdopt({ backendSessionIds: ["s1", "", 3, "s2"], activate: false })).toEqual({
      backendSessionIds: ["s1", "s2"],
      activate: false,
      attemptGenerations: {},
    });
    expect(parseWindowSessionsAdopt({ backend_session_ids: ["s1"] })).toBeNull();
    expect(parseWindowSessionsAdopt({ backendSessionIds: [] })).toBeNull();
    expect(parseWindowSessionsAdopt(null)).toBeNull();
  });
  it("delivers window_sessions_adopt events and drains the boot-time queue with the same shape", async () => {
    events.listen.mockReset();
    core.isTauri.mockReturnValue(true);
    events.listen.mockResolvedValueOnce(vi.fn());
    const handler = vi.fn();
    await onWindowSessionsAdopt(handler);
    expect(events.listen.mock.calls[0][0]).toBe("window_sessions_adopt");
    const deliver = events.listen.mock.calls[0][1];
    deliver({ payload: RUST_ADOPT_PAYLOAD });
    deliver({ payload: { sessionIds: ["s1"] } });
    expect(handler.mock.calls).toEqual([[{ ...RUST_ADOPT_PAYLOAD }]]);

    core.invoke.mockReset();
    core.invoke.mockResolvedValueOnce([RUST_ADOPT_PAYLOAD, { bogus: true }]);
    await expect(takePendingWindowAdoptions()).resolves.toEqual([RUST_ADOPT_PAYLOAD]);
    expect(core.invoke).toHaveBeenCalledWith("cmd_window_take_pending_adoptions", undefined);
  });
  it("delivers to an agent through cmd_agent_deliver with camelCase arguments", async () => {
    core.invoke.mockReset();
    core.isTauri.mockReturnValue(true);
    const reply = { delivery: { stage: "started", requestId: "r1", sessionId: "pane-1", runId: "run-1" } };
    core.invoke.mockResolvedValueOnce(reply);
    await expect(deliverToAgent({ sessionId: "pane-1", text: "notes", requestId: "r1" })).resolves.toEqual(reply);
    expect(core.invoke).toHaveBeenCalledExactlyOnceWith("cmd_agent_deliver", { sessionId: "pane-1", text: "notes", requestId: "r1" });
  });
  it("moves sessions through cmd_window_move_sessions with camelCase arguments", async () => {
    core.invoke.mockReset();
    core.isTauri.mockReturnValue(true);
    core.invoke.mockResolvedValueOnce({ targetLabel: "ws-new", moved: ["s1"], skipped: [], queued: true });
    await expect(
      moveSessionsToWindow({ targetLabel: null, backendSessionIds: ["s1"], workspaceId: "w1" }),
    ).resolves.toEqual({ targetLabel: "ws-new", moved: ["s1"], skipped: [], queued: true });
    expect(core.invoke).toHaveBeenCalledWith("cmd_window_move_sessions", {
      targetLabel: null,
      backendSessionIds: ["s1"],
      workspaceId: "w1",
    });
  });
  it("clones the calling window's persisted session into a new window", async () => {
    core.invoke.mockReset();
    core.isTauri.mockReturnValue(true);
    core.invoke.mockResolvedValueOnce("ws-clone");

    await expect(openNewWindow("main")).resolves.toBe("ws-clone");

    expect(core.invoke).toHaveBeenCalledWith("cmd_window_new", { cloneFrom: "main" });
  });
  beforeEach(async () => {
    core.isTauri.mockReturnValue(true);
    core.invoke.mockReset();
    events.listen.mockReset();
  });

  it("gets the native initial project without a request", async () => {
    core.invoke.mockResolvedValue({ workspaceId: "orca-lite", repoRoot: "/repo/orca-lite" });

    await expect(getInitialProject()).resolves.toEqual({ workspaceId: "orca-lite", repoRoot: "/repo/orca-lite" });
    expect(core.invoke).toHaveBeenCalledWith("cmd_project_initial", undefined);
  });

  it("registers projects through typed native DTOs", async () => {
    core.invoke.mockResolvedValueOnce({ workspaceId: "ferryx", repoRoot: "/repo/ferryx" });

    await expect(registerProject({ workspaceId: "ferryx", repoPath: "/repo/ferryx" })).resolves.toEqual({
      workspaceId: "ferryx",
      repoRoot: "/repo/ferryx",
    });

    expect(core.invoke).toHaveBeenCalledExactlyOnceWith("cmd_project_register", {
      request: { workspaceId: "ferryx", repoPath: "/repo/ferryx" },
    });
  });

  it("lists local branches and tags as worktree base refs", async () => {
    core.invoke.mockResolvedValueOnce({
      branches: [{ name: "main", isCurrent: true }],
      tags: ["v1.0.0"],
    });

    await expect(listProjectRefs("ferryx")).resolves.toEqual({
      branches: [{ name: "main", isCurrent: true }],
      tags: ["v1.0.0"],
    });
    expect(core.invoke).toHaveBeenCalledWith("cmd_project_refs", {
      request: { workspaceId: "ferryx" },
    });
  });

  it("fetches the native effective Ghostty terminal preferences", async () => {
    const preferences = {
      fontFamily: "Noto Sans KR",
      macosOptionAsAlt: true,
      source: "ghostty",
      status: "imported",
      sourcePath: "/Users/test/.config/ghostty/config",
    };
    core.invoke.mockResolvedValue(preferences);

    await expect(getTerminalPreferences()).resolves.toEqual(preferences);
    expect(core.invoke).toHaveBeenCalledWith("cmd_terminal_preferences", undefined);
  });

  it("pushes the resolved app appearance to the terminal", async () => {
    const preferences = { theme: { background: "#fafafa" } };
    core.invoke.mockResolvedValue(preferences);

    await expect(setTerminalAppearance("light")).resolves.toEqual(preferences);
    expect(core.invoke).toHaveBeenCalledWith("cmd_terminal_set_appearance", { appearance: "light" });
  });

  it("spawns terminals with caller-stable clientRequestId, workspace/worktree identity, and an optional cwd slot", async () => {
    core.invoke.mockResolvedValue({ sessionId: "backend-session-1" });

    await expect(
      spawnTerminal({
        workspaceId: "workspace-main",
        worktree: { wsId: "ws-main", slug: "main" },
        clientRequestId: "spawn-logical-action-1",
      }),
    ).resolves.toBe("backend-session-1");

    expect(core.invoke).toHaveBeenCalledWith("cmd_terminal_spawn", {
      request: {
        workspaceId: "workspace-main",
        worktree: { wsId: "ws-main", slug: "main" },
        cwd: null,
        clientRequestId: "spawn-logical-action-1",
        shell: null,
        startup: null,
        inheritFromSessionId: null,
        createOnly: null,
        preparedLocalSplit: null,
        remainingMs: null,
      },
    });
    expect(core.invoke.mock.calls[0][1]).not.toHaveProperty("command");
  });

  it("spawn request includes known cols/rows geometry", async () => {
    core.invoke.mockResolvedValue({ sessionId: "backend-sized" });

    await spawnTerminal({ workspaceId: "workspace-main", worktree: null, cols: 132, rows: 40 });

    expect(core.invoke.mock.calls[0][1].request).toMatchObject({ cols: 132, rows: 40 });
  });

  it.each<{ label: string; cols?: number | null; rows?: number | null }>([
    { label: "absent" },
    { label: "null", cols: null, rows: null },
    { label: "zero", cols: 0, rows: 0 },
    { label: "oversized", cols: 1001, rows: 1001 },
    { label: "fractional", cols: 132.5, rows: 40.5 },
    { label: "NaN", cols: Number.NaN, rows: Number.NaN },
  ])("spawn request omits $label cols/rows so the backend default applies", async ({ cols, rows }) => {
    core.invoke.mockResolvedValue({ sessionId: "backend-default" });

    await spawnTerminal({ workspaceId: "workspace-main", worktree: null, cols, rows });

    const request = core.invoke.mock.calls[0][1].request;
    expect(request).not.toHaveProperty("cols");
    expect(request).not.toHaveProperty("rows");
  });

  it("spawns terminals with custom shell override", async () => {
    core.invoke.mockResolvedValue({ sessionId: "backend-session-2" });

    await expect(
      spawnTerminal({
        workspaceId: "workspace-main",
        worktree: null,
        shell: "pwsh",
      }),
    ).resolves.toBe("backend-session-2");

    expect(core.invoke).toHaveBeenCalledWith("cmd_terminal_spawn", {
      request: {
        workspaceId: "workspace-main",
        worktree: null,
        cwd: null,
        clientRequestId: null,
        shell: "pwsh",
        startup: null,
        inheritFromSessionId: null,
        createOnly: null,
        preparedLocalSplit: null,
        remainingMs: null,
      },
    });
  });

  it.each([undefined, "mhc"] as const)("preserves typed agent-resume startup and launcher %s", async (launcher) => {
    core.invoke.mockResolvedValue({
      sessionId: "backend-resume-1",
      daemonEpoch: "42",
      session: {
        sessionId: "backend-resume-1",
        workspaceId: "workspace-main",
        worktree: null,
        cwd: "/repo",
        cols: 80,
        rows: 24,
        running: true,
      },
    });

    const { spawnTerminalDetailed } = await import("./tauri");
    await expect(
      spawnTerminalDetailed({
        workspaceId: "workspace-main",
        worktree: null,
        clientRequestId: "resume-request-1",
        startup: {
          kind: "agentResume",
          agentType: "omo",
          providerSession: { key: "session_id", id: "provider-1", ...(launcher ? { launcher } : {}) },
        },
      }),
    ).resolves.toMatchObject({
      sessionId: "backend-resume-1",
      daemonEpoch: "42",
      session: { cwd: "/repo", running: true },
    });

    expect(core.invoke).toHaveBeenCalledWith("cmd_terminal_spawn", {
      request: {
        workspaceId: "workspace-main",
        worktree: null,
        cwd: null,
        clientRequestId: "resume-request-1",
        shell: null,
        startup: {
          kind: "agentResume",
          agentType: "omo",
          providerSession: { key: "session_id", id: "provider-1", ...(launcher ? { launcher } : {}) },
        },
        inheritFromSessionId: null,
        createOnly: null,
        preparedLocalSplit: null,
        remainingMs: null,
      },
    });
  });

  it("strips non-serializable values from the spawn request instead of failing IPC", async () => {
    core.invoke.mockResolvedValue({ sessionId: "backend-rescue-1" });

    const polluted = { label: "span" };
    const pollutedRecord = polluted as { __reactFiber$abc?: unknown; constructor?: unknown };
    pollutedRecord.__reactFiber$abc = polluted;
    pollutedRecord.constructor = { name: "HTMLSpanElement" };

    await expect(
      spawnTerminalDetailed({
        workspaceId: "workspace-main",
        worktree: null,
        clientRequestId: "rescue-1",
        shell: polluted as unknown as string,
        startup: {
          kind: "agentResume",
          agentType: "claude",
          providerSession: { key: "session_id", id: "provider-1" },
        },
      }),
    ).resolves.toMatchObject({ sessionId: "backend-rescue-1" });

    const call = core.invoke.mock.calls.at(-1)?.[1] as {
      request: { shell: unknown; startup: unknown };
    };
    expect(() => JSON.stringify(call)).not.toThrow();
    expect(call.request.shell).toBeNull();
    expect(call.request.startup).toEqual({
      kind: "agentResume",
      agentType: "claude",
      providerSession: { key: "session_id", id: "provider-1" },
    });
  });

  it("forwards agentContinue without client argv", async () => {
    core.invoke.mockResolvedValue({ sessionId: "backend-continue-1" });
    const { spawnTerminalDetailed } = await import("./tauri");
    await spawnTerminalDetailed({
      workspaceId: "workspace-main",
      worktree: null,
      startup: {
        kind: "agentContinue",
        agentType: "claude",
        mode: "fork",
        providerSession: { key: "session_id", id: "sess-1" },
        args: ["--dangerously-skip-permissions"],
      } as never,
    });
    const call = core.invoke.mock.calls.at(-1)?.[1] as { request: { startup: unknown } };
    expect(call.request.startup).toEqual({
      kind: "agentContinue",
      agentType: "claude",
      mode: "fork",
      providerSession: { key: "session_id", id: "sess-1" },
    });
  });

  it("forwards a setupCommand startup with only its command", async () => {
    core.invoke.mockResolvedValue({ sessionId: "backend-setup-1" });
    const { spawnTerminalDetailed } = await import("./tauri");
    const command = `bun install && echo "it's ready"`;
    await spawnTerminalDetailed({
      workspaceId: "workspace-main",
      worktree: null,
      startup: { kind: "setupCommand", command, args: ["-x"] } as never,
    });
    const call = core.invoke.mock.calls.at(-1)?.[1] as { request: { startup: unknown } };
    expect(call.request.startup).toEqual({ kind: "setupCommand", command });
  });

  it("sends worktree create DTOs in camelCase", async () => {
    core.invoke.mockResolvedValue({});

    await createWorktree({
      workspaceId: "workspace-main",
      worktree: { wsId: "ws-main", slug: "feature" },
      baseRef: "HEAD",
    });

    expect(core.invoke).toHaveBeenCalledWith("cmd_worktree_create", {
      request: {
        workspaceId: "workspace-main",
        worktree: { wsId: "ws-main", slug: "feature" },
        baseRef: "HEAD",
      },
    });
  });

  it("lists worktrees through a registered workspace identity", async () => {
    core.invoke.mockResolvedValue([]);

    await listWorktrees("workspace-main");

    expect(core.invoke).toHaveBeenCalledWith("cmd_worktree_list", { workspaceId: "workspace-main" });
  });

  it("lists outside-project worktrees through the external listing command", async () => {
    core.invoke.mockResolvedValue([]);

    await listExternalWorktrees("workspace-main");

    expect(core.invoke).toHaveBeenCalledWith("cmd_worktree_list_external", { workspaceId: "workspace-main" });
  });

  it("previews a GitHub issue through a registered workspace identity", async () => {
    const issue = {
      number: 12,
      title: "Parser drops trailing tokens",
      url: "https://github.com/acme/widgets/issues/12",
      body: "Steps to reproduce",
      bodyTruncated: false,
      repository: "acme/widgets",
      suggestedSlug: "issue-12-parser-drops-trailing",
    };
    core.invoke.mockResolvedValue(issue);

    await expect(previewGitHubIssue({ workspaceId: "workspace-main", issueRef: "#12" })).resolves.toEqual(issue);

    expect(core.invoke).toHaveBeenCalledWith("cmd_github_issue_preview", {
      request: { workspaceId: "workspace-main", issueRef: "#12" },
    });
  });

  it("previews an external tracker issue through cmd_tracker_issue_preview", async () => {
    const issue = {
      provider: "linear" as const,
      id: "lin-1",
      key: "ENG-123",
      title: "Fix auth",
      url: "https://linear.app/acme/issue/ENG-123/fix-auth",
      body: "Token refresh race",
      bodyTruncated: false,
      state: "In Progress",
      labels: ["bug"],
      assignee: "Ada",
      suggestedBranchSlug: "lin-eng-123-fix-auth",
    };
    core.invoke.mockResolvedValue(issue);

    await expect(
      previewTrackerIssue({
        workspaceId: "workspace-main",
        provider: "linear",
        issueRef: "ENG-123",
      }),
    ).resolves.toEqual(issue);

    expect(core.invoke).toHaveBeenCalledWith("cmd_tracker_issue_preview", {
      request: {
        workspaceId: "workspace-main",
        provider: "linear",
        issueRef: "ENG-123",
      },
    });
  });

  it("wraps worktree status, preview, safe delete, and destructive delete commands", async () => {
    core.invoke
      .mockResolvedValueOnce({ isDirty: true, files: [] })
      .mockResolvedValueOnce({ branch: "feature", head: "abc", upstream: null, merged: false, ahead: 1, behind: 0 })
      .mockResolvedValue(undefined);
    const request = { workspaceId: "workspace-main", worktree: { wsId: "ws-main", slug: "feature" } };

    await getWorktreeStatus(request);
    await previewWorktreeDelete(request);
    await deleteWorktree({ ...request, deleteBranch: true });
    await deleteWorktreeDestructive({ ...request, deleteBranch: true });

    expect(core.invoke).toHaveBeenNthCalledWith(1, "cmd_worktree_status", { request });
    expect(core.invoke).toHaveBeenNthCalledWith(2, "cmd_worktree_delete_preview", { request });
    expect(core.invoke).toHaveBeenNthCalledWith(3, "cmd_worktree_delete", {
      request: { ...request, deleteBranch: true },
    });
    expect(core.invoke).toHaveBeenNthCalledWith(4, "cmd_worktree_delete_destructive", {
      request: { ...request, deleteBranch: true },
    });
  });

  it("wraps worktree disk scan commands and progress listener", async () => {
    core.invoke
      .mockResolvedValueOnce({ workspaceId: "ws-1", scanId: "s-1", status: "running" })
      .mockResolvedValueOnce(true)
      .mockResolvedValueOnce({ workspaceId: "ws-1", scanId: "s-1", status: "completed" });
    events.listen.mockResolvedValueOnce(vi.fn());

    await startWorktreeDiskScan({ workspaceId: "ws-1", refresh: true });
    await cancelWorktreeDiskScan({ workspaceId: "ws-1", scanId: "s-1" });
    await getWorktreeDiskScanResult("ws-1");
    await onWorktreeDiskScanProgress(vi.fn());

    expect(core.invoke).toHaveBeenNthCalledWith(1, "cmd_worktree_disk_scan_start", {
      workspaceId: "ws-1",
      refresh: true,
    });
    expect(core.invoke).toHaveBeenNthCalledWith(2, "cmd_worktree_disk_scan_cancel", {
      workspaceId: "ws-1",
      scanId: "s-1",
    });
    expect(core.invoke).toHaveBeenNthCalledWith(3, "cmd_worktree_disk_scan_result", {
      workspaceId: "ws-1",
    });
    expect(events.listen).toHaveBeenCalledWith("worktree_disk_scan_progress", expect.any(Function));
  });

  it("wraps terminal signal and terminal session listing", async () => {
    core.invoke.mockResolvedValueOnce(undefined).mockResolvedValueOnce([
      { sessionId: "terminal-1", worktreePath: "/repo/feature" },
    ]);

    await signalTerminal({ sessionId: "terminal-1", signal: "interrupt" });
    await expect(listTerminalSessions()).resolves.toEqual([
      { sessionId: "terminal-1", worktreePath: "/repo/feature" },
    ]);

    expect(core.invoke).toHaveBeenNthCalledWith(1, "cmd_terminal_signal", {
      sessionId: "terminal-1",
      signal: "interrupt",
    });
    expect(core.invoke).toHaveBeenNthCalledWith(2, "cmd_terminal_list", undefined);
  });

  it("says whether the terminal inventory is complete, and rejects where the shell lacks it", async () => {
    core.invoke.mockResolvedValueOnce({ completeness: "partial", sessions: [{ sessionId: "terminal-1", worktreePath: "/repo" }] });
    const listed = await listTerminalInventory();
    expect(core.invoke).toHaveBeenCalledWith("cmd_terminal_inventory", undefined);
    expect([...listed]).toEqual([{ sessionId: "terminal-1", worktreePath: "/repo" }]);
    expect(listed.completeness).toBe("partial");

    core.invoke.mockRejectedValueOnce("Command cmd_terminal_inventory not found");
    await expect(listTerminalInventory()).rejects.toBeDefined();
  });

  it("coalesces overlapping terminal session listings into one in-flight call and one follow-up", async () => {
    const resolvers: Array<(value: unknown) => void> = [];
    core.invoke.mockImplementation((command: string) => {
      expect(command).toBe("cmd_terminal_list");
      return new Promise((resolve) => resolvers.push(resolve));
    });

    const first = listTerminalSessions();
    const waiting = Array.from({ length: 50 }, () => listTerminalSessions());
    expect(core.invoke).toHaveBeenCalledTimes(1);

    resolvers[0]([{ sessionId: "old" }]);
    await expect(first).resolves.toEqual([{ sessionId: "old" }]);
    await vi.waitFor(() => expect(core.invoke).toHaveBeenCalledTimes(2));

    resolvers[1]([{ sessionId: "new" }]);
    for (const pending of waiting) {
      await expect(pending).resolves.toEqual([{ sessionId: "new" }]);
    }
    expect(core.invoke).toHaveBeenCalledTimes(2);

    const later = listTerminalSessions();
    expect(core.invoke).toHaveBeenCalledTimes(3);
    resolvers[2]([]);
    await expect(later).resolves.toEqual([]);
  });

  it("bridges the native Cmd+T menu event into the frontend callback", async () => {
    const unlisten = vi.fn();
    let listener: ((event: { payload: void }) => void) | null = null;
    events.listen.mockImplementation(async (eventName: string, callback: (event: { payload: void }) => void) => {
      expect(eventName).toBe("menu_new_terminal_tab");
      listener = callback;
      return unlisten;
    });
    const handler = vi.fn();

    const dispose = await onNewTerminalTabMenu(handler);
    dispose();
    expect(unlisten).toHaveBeenCalledOnce();
    expect(listener).toBeTypeOf("function");
    if (typeof listener === "function") {
      (listener as (event: { payload: void }) => void)({ payload: undefined });
    }
    expect(handler).toHaveBeenCalledOnce();
  });

  it("bridges the native new-window menu event into the frontend callback", async () => {
    const unlisten = vi.fn();
    let listener: ((event: { payload: void }) => void) | null = null;
    events.listen.mockImplementation(async (eventName: string, callback: (event: { payload: void }) => void) => {
      expect(eventName).toBe("menu_new_window");
      listener = callback;
      return unlisten;
    });
    const handler = vi.fn();

    const dispose = await onNewWindowMenu(handler);
    dispose();
    expect(unlisten).toHaveBeenCalledOnce();
    expect(listener).toBeTypeOf("function");
    if (typeof listener === "function") {
      (listener as (event: { payload: void }) => void)({ payload: undefined });
    }
    expect(handler).toHaveBeenCalledOnce();
  });

  it("bridges the native Cmd+W menu event into the frontend callback", async () => {
    const unlisten = vi.fn();
    let listener: ((event: { payload: void }) => void) | null = null;
    events.listen.mockImplementation(async (eventName: string, callback: (event: { payload: void }) => void) => {
      expect(eventName).toBe("menu_close_tab");
      listener = callback;
      return unlisten;
    });
    const handler = vi.fn();

    const dispose = await onCloseTabMenu(handler);
    dispose();
    expect(unlisten).toHaveBeenCalledOnce();
    expect(listener).toBeTypeOf("function");
    if (typeof listener === "function") {
      (listener as (event: { payload: void }) => void)({ payload: undefined });
    }
    expect(handler).toHaveBeenCalledOnce();
  });

  it("bridges the native copy or interrupt event into the frontend callback", async () => {
    const unlisten = vi.fn();
    let listener: ((event: { payload: void }) => void) | null = null;
    events.listen.mockImplementation(async (eventName: string, callback: (event: { payload: void }) => void) => {
      expect(eventName).toBe("native_terminal_copy_or_interrupt");
      listener = callback;
      return unlisten;
    });
    const handler = vi.fn();

    const dispose = await onNativeTerminalCopyOrInterrupt(handler);
    dispose();
    expect(unlisten).toHaveBeenCalledOnce();
    expect(listener).toBeTypeOf("function");
    if (typeof listener === "function") {
      (listener as (event: { payload: void }) => void)({ payload: undefined });
    }
    expect(handler).toHaveBeenCalledOnce();
  });

  it("normalizes rejected command invocations at the wrapper boundary", async () => {
    core.invoke.mockRejectedValue("backend exploded");

    await expect(
      createWorktree({ workspaceId: "workspace-main", worktree: { wsId: "ws-main", slug: "feature" } }),
    ).rejects.toEqual({
      code: "UNKNOWN",
      message: "Unknown IPC error",
      details: {
        command: "cmd_worktree_create",
        raw: "backend exploded",
      },
    });
  });

  it("I7: does not leak stack traces through details.raw", async () => {
    const err = new Error("boom");
    err.stack = "Error: boom\n    at /Users/someone/secret/path.ts:1:1";
    core.invoke.mockRejectedValueOnce(err);
    const first = await createWorktree({ workspaceId: "w", worktree: { wsId: "ws-main", slug: "f" } }).catch((e) => e);
    expect(first.details.raw).toBe("boom");
    core.invoke.mockRejectedValueOnce({ code: "X", message: "m", details: {}, stack: "at /secret/path.ts:1" });
    const second = await createWorktree({ workspaceId: "w", worktree: { wsId: "ws-main", slug: "f" } }).catch((e) => e);
    expect(second.details.raw).not.toContain("secret");
    expect(second.details.raw).toContain("\"code\":\"X\"");
  });

  it("preserves structured errors and does not parse message strings", () => {
    const structured = { code: "DIRTY_WORKTREE", message: "dirty", details: { worktreeId: "wt-main" } };
    expect(toIpcError(structured)).toStrictEqual(structured);
    const noDetails = { code: "GIT_ERROR", message: "git failed" };
    expect(toIpcError(noDetails)).toEqual({ ...noDetails, details: {} });
    expect(toIpcError("DIRTY_WORKTREE: dirty")).toEqual({
      code: "UNKNOWN",
      message: "Unknown IPC error",
      details: {},
    });
  });

  it("attaches to a terminal session with typed protocol-v2 DTO and optional resume sequence", async () => {
    const mockAttachResponse = {
      sessionId: "term-session-1",
      daemonEpoch: "epoch-100",
      historyStartSequence: "1",
      historyEndSequence: "42",
      history: "aGVsbG8gd29ybGQ=",
      gap: null,
    };
    core.invoke.mockResolvedValue(mockAttachResponse);

    const result = await attachTerminal({ sessionId: "term-session-1", afterSequence: "10" });
    expect(result).toEqual(mockAttachResponse);
    expect(core.invoke).toHaveBeenCalledWith("cmd_terminal_attach", {
      sessionId: "term-session-1",
      afterSequence: "10",
    });

    // Also supports string sessionId overload
    await attachTerminal("term-session-1");
    expect(core.invoke).toHaveBeenCalledWith("cmd_terminal_attach", {
      sessionId: "term-session-1",
      afterSequence: null,
    });
  });

  it("handles non-tauri runtime fallback for attachTerminal", async () => {
    core.isTauri.mockReturnValue(false);

    const result = await attachTerminal({ sessionId: "preview-sess", afterSequence: "5" });
    expect(result).toEqual({
      sessionId: "preview-sess",
      daemonEpoch: null,
      historyStartSequence: null,
      historyEndSequence: null,
      history: "",
      gap: null,
    });
  });

  it("publishes focused terminal payload to native IPC", async () => {
    core.invoke.mockResolvedValue(undefined);

    await publishFocusedTerminal({
      workspaceId: "orca-lite",
      worktreeSlug: "main",
      worktreeLabel: "main",
      backendSessionId: "pty-1",
      activeTabId: "tab-1",
      tabs: [{ id: "tab-1", label: "main" }],
    });

    expect(core.invoke).toHaveBeenCalledWith("cmd_remote_set_active_selection", {
      request: {
        workspaceId: "orca-lite",
        worktreeSlug: "main",
        worktreeLabel: "main",
        sessionId: "pty-1",
        tabId: "tab-1",
        terminalTabs: [{ id: "tab-1", label: "main" }],
        attentionInventory: [],
      },
    });

    // Assert the serialized request contains tabId exactly once without serde alias conflicts
    const serialized = JSON.stringify(core.invoke.mock.calls[0][1].request);
    const tabIdMatches = serialized.match(/"tabId":/g) ?? [];
    expect(tabIdMatches).toHaveLength(1);
    expect(serialized).not.toContain('"activeTabId":');
    expect(serialized).not.toContain('"tabs":');

    // Clear active selection (null payload)
    await publishFocusedTerminal(null);
    expect(core.invoke).toHaveBeenCalledWith("cmd_remote_set_active_selection", {
      request: {
        workspaceId: null,
        worktreeSlug: null,
        worktreeLabel: null,
        sessionId: null,
        tabId: null,
        terminalTabs: [],
        attentionInventory: [],
      },
    });
  });

  it("publishes focused terminal with optional activityState and agentType on terminal tabs", async () => {
    core.invoke.mockResolvedValue(undefined);

    await publishFocusedTerminal({
      attentionInventory: [{
        workspaceId: "other-workspace",
        worktreeSlug: "feature",
        worktreeLabel: "feature",
        state: "waiting",
      }],
      workspaceId: "orca-lite",
      worktreeSlug: "main",
      worktreeLabel: "main",
      backendSessionId: "pty-1",
      activeTabId: "tab-1",
      terminalTabs: [
        { id: "tab-1", label: "main", activityState: "working", agentType: "claude" },
        { id: "tab-2", label: "feature", activityState: "waiting", agentType: "codex" },
      ],
    });

    expect(core.invoke).toHaveBeenCalledWith("cmd_remote_set_active_selection", {
      request: {
        workspaceId: "orca-lite",
        worktreeSlug: "main",
        worktreeLabel: "main",
        sessionId: "pty-1",
        tabId: "tab-1",
        terminalTabs: [
          { id: "tab-1", label: "main", activityState: "working", agentType: "claude" },
          { id: "tab-2", label: "feature", activityState: "waiting", agentType: "codex" },
        ],
        attentionInventory: [{
          workspaceId: "other-workspace",
          worktreeSlug: "feature",
          worktreeLabel: "feature",
          state: "waiting",
        }],
      },
    });
  });

  it("propagates publishFocusedTerminal rejection instead of swallowing errors", async () => {
    const error = new Error("IPC invocation failed");
    core.invoke.mockRejectedValue(error);

    await expect(
      publishFocusedTerminal({
        workspaceId: "orca-lite",
        backendSessionId: "pty-1",
      }),
    ).rejects.toThrow("IPC invocation failed");
  });

  it("listens for remote selection requests and triggers callback", async () => {
    const unlisten = vi.fn();
    let listener: ((event: { payload: any }) => void) | null = null;
    events.listen.mockImplementation(async (eventName: string, callback: (event: { payload: any }) => void) => {
      expect(eventName).toBe("remote_selection_requested");
      listener = callback;
      return unlisten;
    });
    const handler = vi.fn();

    await expect(onRemoteSelectionRequested(handler)).resolves.toBe(unlisten);
    expect(listener).toBeTypeOf("function");
    if (typeof listener === "function") {
      (listener as (event: { payload: any }) => void)({
        payload: { workspaceId: "orca-lite", worktreeSlug: "feature-1", tabId: "tab-2" },
      });
    }
    expect(handler).toHaveBeenCalledWith({ workspaceId: "orca-lite", worktreeSlug: "feature-1", tabId: "tab-2" });
  });

  it("listens for native terminal scrollbar updates", async () => {
    const unlisten = vi.fn();
    let listener: ((event: { payload: unknown }) => void) | null = null;
    events.listen.mockImplementation(async (eventName: string, callback: (event: { payload: unknown }) => void) => {
      expect(eventName).toBe("native_terminal_scrollbar");
      listener = callback;
      return unlisten;
    });
    const handler = vi.fn();

    await expect(onNativeTerminalScrollbar(handler)).resolves.toBe(unlisten);
    expect(listener).toBeTypeOf("function");
    (listener as unknown as (event: { payload: unknown }) => void)({
      payload: { sessionId: "pty-scroll", total: 200, offset: 80, len: 20 },
    });
    expect(handler).toHaveBeenCalledWith({ sessionId: "pty-scroll", total: 200, offset: 80, len: 20 });
  });

  it("invokes backend command to set native terminal scrollbar overlay visibility", async () => {
    core.invoke.mockResolvedValue(undefined);

    await setNativeTerminalScrollbarOverlay("session-overlay-1", true);
    expect(core.invoke).toHaveBeenCalledWith("cmd_native_terminal_set_scrollbar_overlay", {
      sessionId: "session-overlay-1",
      visible: true,
    });

    await setNativeTerminalScrollbarOverlay("session-overlay-1", false);
    expect(core.invoke).toHaveBeenCalledWith("cmd_native_terminal_set_scrollbar_overlay", {
      sessionId: "session-overlay-1",
      visible: false,
    });
  });

  it("invokes backend command to set native terminal attention frame", async () => {
    core.invoke.mockResolvedValue(undefined);

    await setNativeTerminalAttentionFrame("session-attention-1", true);
    expect(core.invoke).toHaveBeenCalledWith("cmd_native_terminal_set_attention_frame", {
      sessionId: "session-attention-1",
      attention: true,
    });

    await setNativeTerminalAttentionFrame("session-attention-1", false);
    expect(core.invoke).toHaveBeenCalledWith("cmd_native_terminal_set_attention_frame", {
      sessionId: "session-attention-1",
      attention: false,
    });
  });

  it("reports DOM overlay input ownership to the host once per transition", async () => {
    core.invoke.mockResolvedValue(undefined);

    await setNativeTerminalDomOverlayInput(true);
    await setNativeTerminalDomOverlayInput(true);
    await setNativeTerminalDomOverlayInput(false);

    // Repeated reports are the common case: every pane observes the same document-wide
    // overlay, so only a real ownership transition may cross the IPC boundary.
    expect(core.invoke.mock.calls).toEqual([
      ["cmd_native_terminal_set_dom_overlay_input", { active: true }],
      ["cmd_native_terminal_set_dom_overlay_input", { active: false }],
    ]);
  });

  it("re-sends DOM overlay input ownership the host never acknowledged", async () => {
    core.invoke.mockRejectedValueOnce(new Error("host busy"));
    await expect(setNativeTerminalDomOverlayInput(true)).rejects.toMatchObject({
      message: "host busy",
    });

    core.invoke.mockResolvedValue(undefined);
    // The host never recorded the failed report, so the identical value must be sent
    // again rather than deduped away, or the wheel stays owned by the wrong surface.
    await setNativeTerminalDomOverlayInput(true);

    expect(core.invoke).toHaveBeenCalledTimes(2);
    expect(core.invoke).toHaveBeenLastCalledWith("cmd_native_terminal_set_dom_overlay_input", {
      active: true,
    });
  });

  it("invokes backend command to scroll native terminal viewport", async () => {
    core.invoke.mockResolvedValue(undefined);

    await scrollNativeTerminal("session-scroll-1", { type: "row", offset: 42 });
    expect(core.invoke).toHaveBeenCalledWith("cmd_native_terminal_scroll", {
      sessionId: "session-scroll-1",
      behavior: { type: "row", offset: 42 },
    });

    await scrollNativeTerminalViewport("session-scroll-2", 99);
    expect(core.invoke).toHaveBeenCalledWith("cmd_native_terminal_scroll", {
      sessionId: "session-scroll-2",
      behavior: { type: "row", offset: 99 },
    });
  });

  it("invokes attention IPC commands with expected Rust command names and payloads", async () => {
    core.invoke.mockResolvedValue({ revision: 1, items: [], stage: [], center: [], counts: { dockBadge: 0, trayCount: 0, inboxStage: 0, inboxCenter: 0, supervisorNeedsYou: 0, worktreesBadge: 0, mailBadge: 0 }, mutedSessions: [] });
    const snapshot = await getAttentionSnapshot();
    expect(snapshot.revision).toBe(1);
    expect(core.invoke).toHaveBeenCalledWith("cmd_attention_get_snapshot", undefined);

    core.invoke.mockResolvedValueOnce(undefined);
    await observeAttention({
      windowLabel: "main",
      activityMode: "worktrees",
      activeSessionRef: "local:sess-1",
      interactedAtMs: 1234,
    });
    expect(core.invoke).toHaveBeenCalledWith("cmd_attention_observe", {
      args: {
        windowLabel: "main",
        activityMode: "worktrees",
        activeSessionRef: "local:sess-1",
        interactedAtMs: 1234,
      },
    });

    core.invoke.mockResolvedValueOnce(undefined);
    await dispatchAttentionAction({ type: "acknowledgeAll" });
    expect(core.invoke).toHaveBeenCalledWith("cmd_attention_action", {
      action: { type: "acknowledgeAll" },
    });

    core.invoke.mockResolvedValueOnce(undefined);
    await submitLocalAttention({
      type: "mailAlert",
      accountId: "acc-1",
      emailId: "msg-1",
      sender: "Alice",
      subject: "Hello",
    });
    expect(core.invoke).toHaveBeenCalledWith("cmd_attention_submit_local", {
      input: expect.objectContaining({ type: "mailAlert", accountId: "acc-1", emailId: "msg-1" }),
    });

    core.invoke.mockResolvedValueOnce(undefined);
    await markAttentionNavigationReady();
    expect(core.invoke).toHaveBeenCalledWith("cmd_attention_navigation_ready", undefined);

    core.invoke.mockResolvedValueOnce({ enabled: true });
    await getNotificationSettings();
    expect(core.invoke).toHaveBeenCalledWith("cmd_notification_settings_get", undefined);

    core.invoke.mockResolvedValueOnce({ enabled: false });
    await setNotificationSettings({ enabled: false } as never);
    expect(core.invoke).toHaveBeenCalledWith("cmd_notification_settings_set", {
      settings: { enabled: false },
    });

    core.invoke.mockResolvedValueOnce({ platform: "macos", permissionStatus: "granted", snapshotRevision: 2, activeItemCount: 0, bannerCount: 0, dockBadgeCount: 0, focusedWindow: "main", windowCount: 1, recentEvents: [] });
    await getNotificationDiagnostics();
    expect(core.invoke).toHaveBeenCalledWith("cmd_notification_diagnostics", undefined);
  });

  it("handles non-tauri fallbacks safely for attention commands", async () => {
    core.isTauri.mockReturnValue(false);

    const snapshot = await getAttentionSnapshot();
    expect(snapshot.revision).toBe(0);
    await expect(observeAttention({ activityMode: "worktrees", activeSessionRef: null })).resolves.toBeUndefined();
    await expect(dispatchAttentionAction({ type: "acknowledgeAll" })).resolves.toBeUndefined();
    expect(core.invoke).not.toHaveBeenCalled();
  });
});

describe("probeNotificationDelivery", () => {
  it("names the argument the Rust command actually binds, so a test notification is really sent", async () => {
    core.invoke.mockResolvedValue({ outcome: "ready", testSubmitted: true });

    await probeNotificationDelivery(true);

    // cmd_notification_probe_delivery takes `send_test: Option<bool>`; Tauri binds camelCase
    // `sendTest`. Any other key is dropped, silently defaulting to false and sending nothing.
    expect(core.invoke).toHaveBeenCalledWith(
      "cmd_notification_probe_delivery",
      { sendTest: true, sound: "system" },
    );
  });

  it("forwards explicit silent delivery without replacing it with system sound", async () => {
    core.invoke.mockResolvedValue({ outcome: "ready", testSubmitted: true });

    await probeNotificationDelivery(true, "silent");

    expect(core.invoke).toHaveBeenCalledWith(
      "cmd_notification_probe_delivery",
      { sendTest: true, sound: "silent" },
    );
  });
});

describe("account enrollment API", () => {
  beforeEach(() => {
    core.invoke.mockReset();
    core.isTauri.mockReturnValue(true);
  });

  it("invokes cmd_account_enrollment_status and returns status", async () => {
    const status: AccountEnrollmentStatus = {
      enrolled: true,
      accountOrigin: "https://relay.example.com",
      enrolledAt: 123456789,
    };
    core.invoke.mockResolvedValueOnce(status);
    const result = await getAccountEnrollmentStatus();
    expect(core.invoke).toHaveBeenCalledWith("cmd_account_enrollment_status", undefined);
    expect(result).toEqual(status);
  });

  it("invokes cmd_account_enroll_this_machine with origin and code", async () => {
    const status: AccountEnrollmentStatus = {
      enrolled: true,
      accountOrigin: "https://relay.example.com",
      enrolledAt: 123456789,
    };
    core.invoke.mockResolvedValueOnce(status);
    const result = await enrollThisMachine("https://relay.example.com", "code-123");
    expect(core.invoke).toHaveBeenCalledWith("cmd_account_enroll_this_machine", {
      origin: "https://relay.example.com",
      enrollmentCode: "code-123",
      sessionToken: null,
    });
    expect(result).toEqual(status);
  });

  it("passes the account session to cmd_account_enroll_this_machine when given", async () => {
    const status: AccountEnrollmentStatus = {
      enrolled: true,
      accountOrigin: "https://relay.example.com",
      enrolledAt: 123456789,
    };
    core.invoke.mockResolvedValueOnce(status);
    await enrollThisMachine("https://relay.example.com", "code-123", "tok");
    expect(core.invoke).toHaveBeenCalledWith("cmd_account_enroll_this_machine", {
      origin: "https://relay.example.com",
      enrollmentCode: "code-123",
      sessionToken: "tok",
    });
  });
});

describe("supervisor panel IPC wrappers", () => {
  beforeEach(() => {
    core.invoke.mockReset();
    core.isTauri.mockReturnValue(true);
  });

  it("keeps the full session ref when answering a supervisor decision", async () => {
    await supervisorAnswer({ sessionRef: "omarchy:s-1", promptId: "p-1", screenRevision: "r-7", optionIndex: 2 });
    expect(core.invoke).toHaveBeenCalledWith("cmd_supervisor_answer", {
      sessionRef: "omarchy:s-1",
      promptId: "p-1",
      screenRevision: "r-7",
      optionIndex: 2,
    });
  });

  it("passes an action Undo under the backend's id argument", async () => {
    await undoSupervisorAction(42);
    expect(core.invoke).toHaveBeenCalledWith("cmd_supervisor_action_undo", { id: 42 });
  });

  it("uses owner-only enablement and the hub start command", async () => {
    await enableAgentControlOwner();
    await startSupervisor();
    expect(core.invoke.mock.calls.map(([command]) => command)).toEqual([
      "cmd_agent_control_enable_owner",
      "cmd_supervisor_start",
    ]);
  });
});

describe("replacementSessionId", () => {
  it("reads the replacing session from a not-found error and ignores a missing or malformed one", () => {
    const notFound = (details?: Record<string, unknown>) => ({ code: "SESSION_NOT_FOUND", message: "gone", details });
    expect(replacementSessionId(notFound({ replacementSessionId: "new-session" }))).toBe("new-session");
    expect(replacementSessionId(notFound())).toBeNull();
    expect(replacementSessionId(notFound({ replacementSessionId: "" }))).toBeNull();
    expect(replacementSessionId(notFound({ replacementSessionId: 7 }))).toBeNull();
  });
});

describe("onWorkspaceLayoutChanged", () => {
  const listeners = new Map<string, (event: { payload: unknown }) => void>();
  const unlisten = vi.fn();

  beforeEach(() => {
    listeners.clear();
    unlisten.mockReset();
    core.isTauri.mockReturnValue(true);
    events.listen.mockReset();
    events.listen.mockImplementation(async (name: string, listener: (event: { payload: unknown }) => void) => {
      listeners.set(name, listener);
      return unlisten;
    });
  });

  async function subscribe() {
    const handler = vi.fn();
    const dispose = await onWorkspaceLayoutChanged(handler);
    return {
      handler,
      dispose,
      own: (payload: unknown) => listeners.get("workspace_layout_changed")!({ payload }),
      paired: (payload: unknown) => listeners.get("paired_workspace_layout_changed")!({ payload }),
    };
  }

  it("reports a document of this machine and of a paired host", async () => {
    const { handler, own, paired, dispose } = await subscribe();
    own({ workspaceId: "ws", worktreeKey: "wt:a", revision: "7" });
    paired({ hostId: "host-1", workspaceId: "ws", worktreeKey: null, revision: "0" });
    expect(handler.mock.calls).toEqual([
      [{ hostId: null, workspaceId: "ws", worktreeKey: "wt:a", revision: 7 }],
      [{ hostId: "host-1", workspaceId: "ws", worktreeKey: null, revision: 0 }],
    ]);
    dispose();
    expect(unlisten).toHaveBeenCalledTimes(2);
  });

  it("reports that every document may have changed", async () => {
    const { handler, own, paired } = await subscribe();
    own({ workspaceId: null });
    paired({ hostId: "host-1", workspaceId: null });
    expect(handler.mock.calls).toEqual([
      [{ hostId: null, workspaceId: null, worktreeKey: null, revision: null }],
      [{ hostId: "host-1", workspaceId: null, worktreeKey: null, revision: null }],
    ]);
  });

  it("ignores malformed payloads", async () => {
    const { handler, own, paired } = await subscribe();
    for (const payload of [
      null,
      "ws",
      {},
      { worktreeKey: null, revision: "7" },
      { workspaceId: 7, worktreeKey: null, revision: "7" },
      { workspaceId: "ws", revision: "7" },
      { workspaceId: "ws", worktreeKey: 7, revision: "7" },
      { workspaceId: "ws", worktreeKey: null },
      { workspaceId: "ws", worktreeKey: null, revision: "seven" },
      { workspaceId: "ws", worktreeKey: null, revision: "-1" },
    ]) {
      own(payload);
      paired(payload && typeof payload === "object" ? { hostId: "host-1", ...payload } : payload);
    }
    paired({ workspaceId: "ws", worktreeKey: null, revision: "7" });
    paired({ workspaceId: null });
    expect(handler).not.toHaveBeenCalled();
  });

  it("drops the first listener when the second cannot be added", async () => {
    events.listen.mockReset();
    events.listen.mockResolvedValueOnce(unlisten).mockRejectedValueOnce(new Error("denied"));
    await expect(onWorkspaceLayoutChanged(vi.fn())).rejects.toThrow("denied");
    expect(unlisten).toHaveBeenCalledOnce();
  });

  it("listens to nothing outside the desktop app", async () => {
    core.isTauri.mockReturnValue(false);
    (await onWorkspaceLayoutChanged(vi.fn()))();
    expect(events.listen).not.toHaveBeenCalled();
  });

  it("asks for the panel again when a session event brings no session", async () => {
    core.isTauri.mockReturnValue(true);
    events.listen.mockReset();
    events.listen.mockResolvedValueOnce(vi.fn());
    const handler = vi.fn();
    await onSupervisorPanelEvent(handler);
    const deliver = events.listen.mock.calls[0][1];
    // What a machine sends a device that has no agent control there, or not yet.
    deliver({ payload: { type: "panel.session", sessionRef: "mac:s1", sessionId: "s1", state: "idle", sequence: 3 } });
    expect(handler.mock.calls).toEqual([[{ type: "panel.resync", reason: "sessionUnavailable", sessionRef: "mac:s1" }]]);
    const full = { type: "panel.session", sessionRef: "mac:s1", session: { sessionRef: "mac:s1", state: "idle" } };
    deliver({ payload: full });
    expect(handler).toHaveBeenLastCalledWith(full);
  });
});
