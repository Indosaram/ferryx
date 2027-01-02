import { describe, expect, it } from "vitest";
import {
  buildDropToPtyDescriptor,
  buildMidThreadHandoffSummary,
  DEFAULT_PANE_EXECUTION_MODE,
  formatStructuredUsageSummary,
  isStructuredExecutionMode,
  normalizePaneExecutionMode,
  paneExecutionModeKind,
  paneExecutionModesEqual,
  resolvePaneExecutionMode,
} from "./paneExecutionMode";
import { createLayoutState } from "../state/layout";
import { workspaceReducer, type WorkspaceState } from "../state/workspaceStore";
import {
  deserializeWorkspaceState,
  serializeWorkspaceState,
  sessionPersistenceKey,
} from "./sessionPersistence";
import type { TerminalSession } from "./types";

function makeSession(overrides: Partial<TerminalSession> = {}): TerminalSession {
  return {
    id: "sess-1",
    cwd: "/repo/.ferryx-worktrees/ws-1/dual-mode",
    worktreePath: "/repo/.ferryx-worktrees/ws-1/dual-mode",
    workspaceId: "ws-1",
    worktree: { wsId: "ws-1", slug: "dual-mode" },
    backendSessionId: "be-1",
    lifecycle: "running",
    agentType: "claude",
    providerSession: { key: "session_id", id: "c18f-uuid-456" },
    ...overrides,
  };
}

describe("paneExecutionMode", () => {
  it("defaults absent, null, or pty metadata to Terminal PTY", () => {
    expect(resolvePaneExecutionMode(undefined)).toEqual(DEFAULT_PANE_EXECUTION_MODE);
    expect(resolvePaneExecutionMode(null)).toEqual({ mode: "pty" });
    expect(resolvePaneExecutionMode("pty")).toEqual({ mode: "pty" });
    expect(paneExecutionModeKind(undefined)).toBe("pty");
    expect(isStructuredExecutionMode(undefined)).toBe(false);
    expect(normalizePaneExecutionMode({ mode: "pty" })).toBeUndefined();
    expect(normalizePaneExecutionMode({ mode: "structured", harnessId: "   " })).toBeUndefined();
  });

  it("normalizes and compares structured execution mode metadata", () => {
    const normalized = normalizePaneExecutionMode({
      mode: "structured",
      harnessId: " Claude ",
      modelId: " claude-sonnet-4-6 ",
      effort: " high ",
      threadId: " th-1 ",
    });
    expect(normalized).toEqual({
      mode: "structured",
      harnessId: "claude",
      modelId: "claude-sonnet-4-6",
      effort: "high",
      threadId: "th-1",
    });
    expect(isStructuredExecutionMode(normalized)).toBe(true);
    expect(paneExecutionModesEqual(normalized, {
      mode: "structured",
      harnessId: "claude",
      modelId: "claude-sonnet-4-6",
      effort: "high",
      threadId: "th-1",
    })).toBe(true);
    expect(paneExecutionModesEqual(undefined, { mode: "pty" })).toBe(true);
    expect(paneExecutionModesEqual({ mode: "pty" }, normalized)).toBe(false);
  });

  it("builds a bounded handoff summary retaining recent messages", () => {
    const turns = Array.from({ length: 8 }, (_, idx) => ({
      role: idx % 2 === 0 ? "user" : "assistant",
      text: `Message ${idx + 1}: ${"context ".repeat(20)}`,
    }));
    const summary = buildMidThreadHandoffSummary(turns, {
      fromHarness: "claude",
      toHarness: "codex",
      worktreePath: "/repo/.ferryx-worktrees/ws-1/dual-mode",
      maxChars: 340,
    });
    expect(summary.length).toBeLessThanOrEqual(340);
    expect(summary).toContain("Handoff from claude to codex");
    expect(summary).toContain("earlier");
    expect(summary).toContain("Message 8");
  });

  it("builds DropToPtyDescriptor with native --resume for same harness and handoff for cross harness", () => {
    const session = makeSession({
      executionMode: {
        mode: "structured",
        harnessId: "claude",
        modelId: "claude-sonnet-4-6",
        effort: "high",
        threadId: "c18f-uuid-456",
      },
    });

    const same = buildDropToPtyDescriptor(session);
    expect(same).toMatchObject({
      cwd: "/repo/.ferryx-worktrees/ws-1/dual-mode",
      worktreeSlug: "dual-mode",
      agentId: "claude",
      conversationId: "c18f-uuid-456",
      resumeCommand: ["claude", "--resume", "c18f-uuid-456"],
      modelId: "claude-sonnet-4-6",
      effort: "high",
      nativeResume: true,
      handoffSummary: null,
    });

    const codexSession = makeSession({
      agentType: "codex",
      providerSession: null,
      executionMode: {
        mode: "structured",
        harnessId: "codex",
        threadId: "0196-codex-thread",
      },
    });
    const codexDrop = buildDropToPtyDescriptor(codexSession);
    expect(codexDrop.resumeCommand).toEqual(["codex", "resume", "0196-codex-thread"]);
    expect(codexDrop.nativeResume).toBe(true);

    const cross = buildDropToPtyDescriptor(session, {
      targetHarness: "codex",
      recentTurns: [{ role: "user", text: "Fix the race in pane store" }],
    });
    expect(cross.agentId).toBe("codex");
    expect(cross.conversationId).toBeNull();
    expect(cross.resumeCommand).toBeNull();
    expect(cross.nativeResume).toBe(false);
    expect(cross.handoffSummary).toContain("Fix the race in pane store");
  });

  it("formats token and USD cost usage badges cleanly", () => {
    expect(formatStructuredUsageSummary({ inputTokens: 400, outputTokens: 200, totalTokens: 600 })).toBe("600 tok");
    expect(formatStructuredUsageSummary({ inputTokens: 1000, outputTokens: 500, totalTokens: 1500, costUsd: 0.0042 })).toBe("1.5k tok · $0.0042");
    expect(formatStructuredUsageSummary({ inputTokens: 1200000, outputTokens: 50000, totalTokens: 1250000, costUsd: 0.42 })).toBe("1.3M tok · $0.42");
  });

  it("updates executionMode in workspaceReducer and persists structured mode while omitting default PTY", () => {
    const session = makeSession();
    const tab = { id: "tab-1", label: "Claude", sessionId: session.id };
    const initial: WorkspaceState = {
      workspaceId: "ws-1",
      worktrees: [{
        path: session.cwd,
        head: "abc123",
        branch: "refs/heads/ferryx/ws-1/dual-mode",
        bare: false,
        detached: false,
        locked: null,
        prunable: null,
      }],
      activeWorktreePath: session.cwd,
      layout: createLayoutState([tab], tab.id),
      sessions: { [session.id]: session },
    };

    // Default PTY sessions omit executionMode when serialized.
    const serializedPty = serializeWorkspaceState("ws-1", "/repo", initial);
    expect(serializedPty.workspaces["ws-1"]?.terminalSessions[session.id]?.executionMode).toBeUndefined();

    // Switching to structured updates reducer state and persistence key.
    const beforeKey = sessionPersistenceKey(initial.sessions);
    const structuredState = workspaceReducer(initial, {
      type: "SET_SESSION_EXECUTION_MODE",
      sessionId: session.id,
      executionMode: {
        mode: "structured",
        harnessId: "codex",
        modelId: "gpt-5.4",
        effort: "medium",
        threadId: "th-codex-1",
      },
    });
    expect(structuredState.sessions[session.id]?.executionMode).toEqual({
      mode: "structured",
      harnessId: "codex",
      modelId: "gpt-5.4",
      effort: "medium",
      threadId: "th-codex-1",
    });
    expect(sessionPersistenceKey(structuredState.sessions)).not.toBe(beforeKey);

    const serializedStructured = serializeWorkspaceState("ws-1", "/repo", structuredState);
    expect(serializedStructured.workspaces["ws-1"]?.terminalSessions[session.id]?.executionMode).toEqual({
      mode: "structured",
      harnessId: "codex",
      modelId: "gpt-5.4",
      effort: "medium",
      threadId: "th-codex-1",
    });

    const restored = deserializeWorkspaceState(
      "ws-1",
      serializedStructured,
      [],
    );
    expect(restored?.sessions[session.id]?.executionMode).toEqual({
      mode: "structured",
      harnessId: "codex",
      modelId: "gpt-5.4",
      effort: "medium",
      threadId: "th-codex-1",
    });

    // Switching back to PTY clears persisted executionMode on next save.
    const backToPty = workspaceReducer(structuredState, {
      type: "SET_SESSION_EXECUTION_MODE",
      sessionId: session.id,
      executionMode: { mode: "pty" },
    });
    expect(backToPty.sessions[session.id]?.executionMode).toEqual({ mode: "pty" });
    const serializedBack = serializeWorkspaceState("ws-1", "/repo", backToPty);
    expect(serializedBack.workspaces["ws-1"]?.terminalSessions[session.id]?.executionMode).toBeUndefined();
  });
});
