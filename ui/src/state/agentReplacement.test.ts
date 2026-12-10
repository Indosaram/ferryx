import { beforeEach, describe, expect, it } from "vitest";
import { createLayoutState } from "./layout";
import { resetAttentionEngagementClocksForTests, workspaceReducer, type WorkspaceState } from "./workspaceStore";
import { isAgentReplacement } from "../lib/agentResume";
import type { AgentProviderSession } from "../lib/types";

beforeEach(() => resetAttentionEngagementClocksForTests());

const CLAUDE_CONVERSATION: AgentProviderSession = { key: "session_id", id: "claude-conv" };

function fixture(agentType: string | null, providerSession: AgentProviderSession | null = null): WorkspaceState {
  const state: WorkspaceState = {
    workspaceId: "replacement-test",
    worktrees: [{ path: "/repo", head: "abc", branch: "main", bare: false, detached: false, locked: null, prunable: null }],
    activeWorktreePath: "/repo",
    sessions: {},
    layout: createLayoutState(),
    unreadTabIds: {},
    unreadWorktreePaths: {},
  };
  return workspaceReducer(state, {
    type: "ADD_TAB_WITH_SESSION",
    tab: { id: "a", label: "a", sessionId: "a" },
    session: {
      id: "a",
      cwd: "/repo",
      workspaceId: "replacement-test",
      backendSessionId: "backend-a",
      worktree: null,
      lifecycle: "working",
      ...(agentType ? { agentType } : {}),
      ...(providerSession ? { providerSession } : {}),
    },
  });
}

function report(
  state: WorkspaceState,
  agentType: string,
  options: { authoritativeIdentity?: boolean; state?: "working" | "idle" } = {},
): WorkspaceState {
  return workspaceReducer(state, {
    type: "SESSION_SCREEN_ACTIVITY",
    tabId: "a",
    sessionId: "a",
    state: options.state ?? "idle",
    ruleId: "",
    manifestId: agentType,
    agentType,
    ...(options.authoritativeIdentity ? { authoritativeIdentity: true } : {}),
  });
}

describe("a different agent replacing the pane's agent", () => {
  it("replaces the latched identity and drops the old conversation on a process sighting", () => {
    let state = fixture("claude", CLAUDE_CONVERSATION);
    state = report(state, "claude", { state: "working" });
    state = report(state, "codex", { authoritativeIdentity: true });
    expect(state.sessions.a.agentType).toBe("codex");
    expect(state.sessions.a.providerSession ?? null).toBeNull();
    expect(state.activityBySessionId?.a).toBeUndefined();
  });

  it("keeps the latched identity for a report that is not process evidence", () => {
    let state = fixture("claude", CLAUDE_CONVERSATION);
    state = report(state, "codex");
    expect(state.sessions.a.agentType).toBe("claude");
    expect(state.sessions.a.providerSession).toEqual(CLAUDE_CONVERSATION);
  });

  it("does not treat a family alias as a replacement", () => {
    expect(isAgentReplacement("omo", "maho")).toBe(false);
    expect(isAgentReplacement("cursor-agent", "cursor")).toBe(false);
    expect(isAgentReplacement("Claude", "claude")).toBe(false);
    expect(isAgentReplacement(null, "codex")).toBe(false);
    expect(isAgentReplacement("claude", null)).toBe(false);
    expect(isAgentReplacement("claude", "codex")).toBe(true);
    let state = fixture("claude", CLAUDE_CONVERSATION);
    state = report(state, "claude", { authoritativeIdentity: true });
    expect(state.sessions.a.providerSession).toEqual(CLAUDE_CONVERSATION);
  });

  it("lets the renderer's probe fill the pane's own conversation but never another agent's", () => {
    let state = fixture("claude", CLAUDE_CONVERSATION);
    state = workspaceReducer(state, {
      type: "APPLY_PROVIDER_SESSION",
      sessionId: "a",
      providerSession: { key: "session_id", id: "codex-conv" },
      agentType: "codex",
    });
    expect(state.sessions.a.providerSession).toEqual(CLAUDE_CONVERSATION);
    state = workspaceReducer(state, {
      type: "APPLY_PROVIDER_SESSION",
      sessionId: "a",
      providerSession: { key: "session_id", id: "claude-new" },
      agentType: "claude",
    });
    expect(state.sessions.a.providerSession).toEqual({ key: "session_id", id: "claude-new" });
    // An engine-hosted pane keeps accepting the hosted agent's conversation.
    let hosted = fixture("omo");
    hosted = workspaceReducer(hosted, {
      type: "APPLY_PROVIDER_SESSION",
      sessionId: "a",
      providerSession: { key: "session_id", id: "codex-conv" },
      agentType: "codex",
    });
    expect(hosted.sessions.a.providerSession).toEqual({ key: "session_id", id: "codex-conv" });
  });
});
