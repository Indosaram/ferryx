import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createLayoutState } from "./layout";
import {
  markSessionEngagementForAttention,
  ATTENTION_SUPPRESSION_WINDOW_MS,
  resetAttentionEngagementClocksForTests,
  workspaceReducer,
  type WorkspaceState,
} from "./workspaceStore";

function fixture(): WorkspaceState {
  let state: WorkspaceState = {
    workspaceId: "automation-attention-test",
    worktrees: [{ path: "/repo", head: "abc", branch: "main", bare: false, detached: false, locked: null, prunable: null }],
    activeWorktreePath: "/repo",
    sessions: {}, layout: createLayoutState(), unreadTabIds: {}, unreadWorktreePaths: {},
  };
  // Two tabs so the observed session's tab stays backgrounded (the second ADD activates "b"):
  // assertions here must not ride on active-tab auto-acknowledgment.
  for (const id of ["a", "b"] as const) {
    state = workspaceReducer(state, {
      type: "ADD_TAB_WITH_SESSION",
      tab: { id, label: id, sessionId: id },
      session: { id, cwd: "/repo", workspaceId: "automation-attention-test", backendSessionId: `backend-${id}`, worktree: null, lifecycle: "working" },
    });
  }
  return state;
}

const screen = (state: WorkspaceState, value: "working" | "blocked" | "idle") =>
  workspaceReducer(state, { type: "SESSION_SCREEN_ACTIVITY", tabId: "a", sessionId: "a", state: value, ruleId: "test", manifestId: "omo" });

describe("automation turn attention", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(10_000);
    resetAttentionEngagementClocksForTests();
  });
  afterEach(() => vi.useRealTimers());

  it("keeps every fresh unattended completion unread without engagement clocks", () => {
    let state = screen(screen(fixture(), "working"), "idle");
    expect(state.activityBySessionId?.a).toMatchObject({ state: "done", seen: false, notificationSuppressed: false });
    state = screen(screen(state, "working"), "idle");
    expect(state.activityBySessionId?.a).toMatchObject({ state: "done", seen: false, notificationSuppressed: false, episodeAtMs: 10_000 });
  });

  it("replays a completion from the same reducer input without suppressing it", () => {
    const working = screen(fixture(), "working");
    const first = screen(working, "idle");
    const replay = screen(working, "idle");
    expect(first.activityBySessionId?.a).toMatchObject({ state: "done", seen: false, notificationSuppressed: false });
    expect(replay.activityBySessionId?.a).toEqual(first.activityBySessionId?.a);
    expect(replay.unreadTabIds).toEqual(first.unreadTabIds);
  });

  it("does not share completion episodes between independent workspace states", () => {
    const first = screen(screen(fixture(), "working"), "idle");
    const independent = screen(screen(fixture(), "working"), "idle");
    expect(first.activityBySessionId?.a).toMatchObject({ seen: false, notificationSuppressed: false });
    expect(independent.activityBySessionId?.a).toMatchObject({ seen: false, notificationSuppressed: false });
  });

  it("keeps restored snapshots from suppressing the first live completion", () => {
    let state = fixture();
    state = workspaceReducer(state, {
      type: "SESSION_SCREEN_ACTIVITY", tabId: "a", sessionId: "a", state: "idle",
      ruleId: "test", manifestId: "omo", isSnapshot: true,
    });
    expect(state.activityBySessionId?.a).toMatchObject({ seen: true, notificationSuppressed: true });
    state = screen(screen(state, "working"), "idle");
    expect(state.activityBySessionId?.a).toMatchObject({ seen: false, notificationSuppressed: false });
  });

  it("keeps a completion loud when the user engaged after the previous episode", () => {
    let state = fixture();
    state = screen(state, "working");
    state = screen(state, "idle");
    markSessionEngagementForAttention("a");
    state = screen(state, "working");
    state = screen(state, "idle");
    expect(state.activityBySessionId?.a).toMatchObject({ state: "done", seen: false, notificationSuppressed: false });
  });

  it("never quiets waiting even without engagement", () => {
    let state = fixture();
    state = screen(state, "working");
    state = screen(state, "idle");
    state = screen(state, "working");
    state = screen(state, "blocked");
    expect(state.activityBySessionId?.a).toMatchObject({ state: "waiting", seen: false, notificationSuppressed: false });
  });

  it("records a fresh unread completion after waiting", () => {
    let state = screen(screen(fixture(), "working"), "blocked");
    expect(state.activityBySessionId?.a).toMatchObject({ state: "waiting", seen: false });
    state = screen(screen(state, "working"), "idle");
    expect(state.activityBySessionId?.a).toMatchObject({ state: "done", seen: false, notificationSuppressed: false });
  });

  it("preserves episode time on refresh and stamps fresh episodes", () => {
    let state = screen(screen(fixture(), "working"), "idle");
    expect(state.activityBySessionId?.a.episodeAtMs).toBe(10_000);
    vi.setSystemTime(11_000);
    state = screen(state, "idle");
    expect(state.activityBySessionId?.a.episodeAtMs).toBe(10_000);
    state = screen(screen(state, "working"), "idle");
    expect(state.activityBySessionId?.a).toMatchObject({ seen: false, notificationSuppressed: false, episodeAtMs: 11_000 });
  });

  it("consumes only the armed reconnect blip, not subsequent unattended work", () => {
    const working = screen(fixture(), "working");
    const armed = workspaceReducer(working, { type: "SUPPRESS_NEXT_ATTENTION", sessionId: "a" });
    const blip = screen(armed, "idle");
    expect(blip.activityBySessionId?.a).toMatchObject({ seen: true, notificationSuppressed: true });
    expect(blip.attentionSuppressions?.a).toBeUndefined();
    expect(screen(screen(blip, "working"), "idle").activityBySessionId?.a).toMatchObject({ seen: false, notificationSuppressed: false });
    vi.setSystemTime(10_000 + ATTENTION_SUPPRESSION_WINDOW_MS + 1);
    expect(screen(armed, "idle").activityBySessionId?.a).toMatchObject({ seen: false, notificationSuppressed: false });
  });
});
