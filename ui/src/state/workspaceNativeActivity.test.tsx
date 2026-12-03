import { act, renderHook, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { clearWorkspaceSnapshot, getWorkspaceSnapshot } from "./workspaceSnapshotCache";
import { clearHmrWorkspaceState } from "./hmrWorkspaceState";
import { setLocalSplitPersistence } from "../lib/localSplitLifecycle";
import { emitNativeTerminalPresentation, getDurableNativeBinding, resetNativeTerminalLifecycleForTest } from "../lib/nativeTerminalLifecycle";
import { noteObservationInteraction } from "../lib/observationInteraction";

import type { NativeTerminalAgentStatePayload, NativeTerminalBellPayload, NativeTerminalTitlePayload, Worktree } from "../lib/types";

/**
 * Guards the defect a green suite missed: activity was fed by the legacy `terminal_output` OSC
 * scanner, which native-ghostty sessions never stream. Only the native events reach background
 * tabs, whose panes `TerminalSplitView` unmounts.
 */
const nativeListeners = vi.hoisted(() => ({
  title: new Set<(payload: NativeTerminalTitlePayload) => void>(),
  bell: new Set<(payload: NativeTerminalBellPayload) => void>(),
  agentState: new Set<(payload: NativeTerminalAgentStatePayload) => void>(),
  focus: new Set<(sessionId: string) => void>(),
}));

vi.mock("../lib/tauri", () => ({
  DEFAULT_WORKSPACE_ID: "default",
  isTauriRuntime: vi.fn(() => true),
  spawnTerminal: vi.fn(async () => "backend-1"),
  closeTerminal: vi.fn(async () => undefined),
  getTerminalCwd: vi.fn(async () => "/repo/main"),
  waitForTerminalExit: vi.fn(async () => undefined),
  discoverAgentProviderSession: vi.fn(async () => null),
  onNativeTerminalTitle: vi.fn(async (handler: (payload: NativeTerminalTitlePayload) => void) => {
    nativeListeners.title.add(handler);
    return () => nativeListeners.title.delete(handler);
  }),
  onNativeTerminalBell: vi.fn(async (handler: (payload: NativeTerminalBellPayload) => void) => {
    nativeListeners.bell.add(handler);
    return () => nativeListeners.bell.delete(handler);
  }),
  onNativeTerminalAgentState: vi.fn(async (handler: (payload: NativeTerminalAgentStatePayload) => void) => {
    nativeListeners.agentState.add(handler);
    return () => nativeListeners.agentState.delete(handler);
  }),
  onNativeTerminalFocus: vi.fn(async (handler: (sessionId: string) => void) => {
    nativeListeners.focus.add(handler);
    return () => nativeListeners.focus.delete(handler);
  }),
  getSupervisorPanel: vi.fn(async () => ({ decisions: [], handling: [], sessions: [], log: [], rules: [], paused: false, setupRequired: true })),
  onSupervisorPanelEvent: vi.fn(async () => () => undefined),
}));

const { useWorkspaceStore } = await import("./workspaceStore");
type WorkspaceServices = import("./workspaceStore").WorkspaceServices;

const worktree: Worktree = {
  path: "/repo/main",
  head: "abc123",
  branch: "refs/heads/orca/ws-main/main",
  bare: false,
  detached: false,
  locked: null,
  prunable: null,
};

function services(): WorkspaceServices {
  let backendCounter = 1;
  return {
    ensureTerminalEvents: vi.fn(async () => undefined),
    spawnTerminal: vi.fn(async () => `backend-${backendCounter++}`),
    getTerminalCwd: vi.fn(async () => worktree.path),
    closeTerminal: vi.fn(async () => undefined),
    waitForTerminalExit: vi.fn(async () => undefined),
    splitOperation: async (request) => {
      await Promise.resolve();
      if (request.action === "prepare") return { action: "prepare", prepared: {
        identity: { requestId: request.requestId, originEpoch: "7", expiresAtUnixMs: Date.now() + 60_000 },
        workspaceId: request.request.workspaceId, worktree: request.request.worktree,
        cwd: worktree.path, shell: null, cols: 80, rows: 24,
      } };
      return { action: request.action, operation: request.action === "cancel"
        ? { state: "cancelled" } : { state: "absent", canCreate: true } };
    },
    splitCreate: async () => {
      const sessionId = `backend-${backendCounter++}`;
      return { sessionId, daemonEpoch: "7", session: { sessionId, incarnation: `life:${sessionId}`,
        cwd: worktree.path, cols: 80, rows: 24, running: true } };
    },
    splitAttach: async (request) => {
      await Promise.resolve();
      const sessionId = typeof request === "string" ? request : request.sessionId;
      const attachTuple = getDurableNativeBinding(sessionId)!;
      expect(persistedSessions.get(attachTuple.frontendSessionId)?.spawnIntent?.attachTuple).toEqual(attachTuple);
      emitNativeTerminalPresentation(attachTuple);
      return { sessionId, daemonEpoch: "7", historyStartSequence: null,
        historyEndSequence: null, history: "", gap: null, attachTuple };
    },
  };
}

const persistedSessions = new Map<string, import("../lib/types").TerminalSession>();

function emitNativeTitle(payload: NativeTerminalTitlePayload): void {
  for (const listener of nativeListeners.title) listener(payload);
}

function emitNativeBell(payload: NativeTerminalBellPayload): void {
  for (const listener of nativeListeners.bell) listener(payload);
}

function emitNativeAgentState(payload: NativeTerminalAgentStatePayload): void {
  for (const listener of nativeListeners.agentState) listener(payload);
}

function emitNativeFocus(sessionId: string): void {
  for (const listener of nativeListeners.focus) listener(sessionId);
}

describe("workspace store native activity subscription", () => {
  afterEach(() => { setLocalSplitPersistence(undefined); vi.restoreAllMocks(); });
  beforeEach(() => {
    persistedSessions.clear();
    resetNativeTerminalLifecycleForTest();
    setLocalSplitPersistence(async owner => {
      await Promise.resolve();
      persistedSessions.set(owner.id, structuredClone(owner));
    });
    clearWorkspaceSnapshot();
    clearHmrWorkspaceState();
    nativeListeners.title.clear();
    nativeListeners.bell.clear();
    nativeListeners.agentState.clear();
    nativeListeners.focus.clear();
  });

  it("keeps active-pane completion unread while the whole window is unfocused", async () => {
    vi.spyOn(document, "hasFocus").mockReturnValue(false);
    const { result } = renderHook(() => useWorkspaceStore({ workspaceId: "unfocused", initialWorktrees: [worktree], services: services() }));
    await act(async () => { await result.current.openTab(worktree); });
    act(() => {
      emitNativeAgentState({ sessionId: "backend-1", state: "working", ruleId: "test", manifestId: "omo" });
      emitNativeAgentState({ sessionId: "backend-1", state: "idle", ruleId: "test", manifestId: "omo" });
    });
    expect(Object.values(result.current.state.activityBySessionId ?? {})[0]?.seen).toBe(false);
    expect(result.current.unreadBadgeCount).toBe(1);
  });

  it("restores mounted agent snapshots quietly, then reports the next live completion once", async () => {
    vi.spyOn(document, "hasFocus").mockReturnValue(false);
    const { result } = renderHook(() => useWorkspaceStore({ workspaceId: "mounted", initialWorktrees: [worktree], services: services() }));
    await act(async () => { await result.current.openTab(worktree); });
    await waitFor(() => expect(nativeListeners.agentState.size).toBeGreaterThan(0));

    const received: Array<{ state: string; previousState?: string; suppressed?: boolean }> = [];
    result.current.subscribeActivityNotification((event) => received.push({
      state: event.state,
      previousState: event.previousState,
      suppressed: event.notificationSuppressed,
    }));

    act(() => {
      emitNativeAgentState({ sessionId: "backend-1", state: "idle", ruleId: "prompt", manifestId: "omo", isSnapshot: true });
    });
    const localSessionId = Object.values(result.current.state.sessions)[0]!.id;
    expect(result.current.state.activityBySessionId?.[localSessionId]).toMatchObject({
      state: "done", agentType: "omo", seen: true, notificationSuppressed: true,
    });
    expect(result.current.unreadBadgeCount).toBe(0);
    expect(result.current.state.unreadTabIds).toEqual({});

    act(() => {
      emitNativeAgentState({ sessionId: "backend-1", state: "working", ruleId: "run", manifestId: "omo", isSnapshot: true });
    });
    expect(result.current.state.activityBySessionId?.[localSessionId]?.state).toBe("working");

    act(() => {
      emitNativeAgentState({ sessionId: "backend-1", state: "idle", ruleId: "prompt", manifestId: "omo", isSnapshot: true });
      emitNativeAgentState({ sessionId: "backend-1", state: "blocked", ruleId: "approval", manifestId: "omo", isSnapshot: true });
    });
    expect(result.current.state.activityBySessionId?.[localSessionId]).toMatchObject({
      state: "waiting", seen: true, notificationSuppressed: true,
    });
    expect(result.current.unreadBadgeCount).toBe(0);

    act(() => {
      emitNativeAgentState({ sessionId: "backend-1", state: "working", ruleId: "run", manifestId: "omo" });
      emitNativeAgentState({ sessionId: "backend-1", state: "idle", ruleId: "prompt", manifestId: "omo" });
    });
    expect(result.current.state.activityBySessionId?.[localSessionId]).toMatchObject({
      state: "done", seen: false, notificationSuppressed: false,
    });
    expect(result.current.unreadBadgeCount).toBe(1);
    expect(received.filter((event) => event.state === "done" && event.suppressed !== true)).toHaveLength(1);
  });

  it("clears stale unread completion edges when a mounted idle snapshot is replayed", async () => {
    vi.spyOn(document, "hasFocus").mockReturnValue(false);
    const { result } = renderHook(() => useWorkspaceStore({ workspaceId: "stale", initialWorktrees: [worktree], services: services() }));
    await act(async () => { await result.current.openTab(worktree); });

    act(() => {
      emitNativeAgentState({ sessionId: "backend-1", state: "working", ruleId: "run", manifestId: "omo" });
      emitNativeAgentState({ sessionId: "backend-1", state: "idle", ruleId: "prompt", manifestId: "omo" });
    });
    expect(result.current.unreadBadgeCount).toBe(1);

    act(() => {
      emitNativeAgentState({ sessionId: "backend-1", state: "idle", ruleId: "prompt", manifestId: "omo", isSnapshot: true });
      emitNativeAgentState({ sessionId: "backend-1", state: "idle", ruleId: "prompt", manifestId: "omo", isSnapshot: true });
    });
    expect(Object.values(result.current.state.activityBySessionId ?? {})[0]).toMatchObject({
      state: "done", seen: true, notificationSuppressed: true,
    });
    expect(result.current.state.unreadTabIds).toEqual({});
    expect(result.current.state.unreadWorktreePaths).toEqual({});
    expect(result.current.unreadBadgeCount).toBe(0);
  });

  it("restores an initial blocked snapshot as already-seen attention", async () => {
    vi.spyOn(document, "hasFocus").mockReturnValue(false);
    const { result } = renderHook(() => useWorkspaceStore({ workspaceId: "blocked", initialWorktrees: [worktree], services: services() }));
    await act(async () => { await result.current.openTab(worktree); });

    act(() => {
      emitNativeAgentState({ sessionId: "backend-1", state: "blocked", ruleId: "approval", manifestId: "omo", isSnapshot: true });
    });

    expect(Object.values(result.current.state.activityBySessionId ?? {})[0]).toMatchObject({
      state: "waiting", agentType: "omo", seen: true, notificationSuppressed: true,
    });
    expect(result.current.state.unreadTabIds).toEqual({});
    expect(result.current.unreadBadgeCount).toBe(0);
  });

  it("restores parked snapshots quietly and preserves the next live notification edge", async () => {
    vi.spyOn(document, "hasFocus").mockReturnValue(false);
    const svc = services();
    const { result, rerender } = renderHook(({ workspaceId }) => useWorkspaceStore({ workspaceId, initialWorktrees: [worktree], services: svc }),
      { initialProps: { workspaceId: "project-a" } });
    await act(async () => { await result.current.openTab(worktree); });
    const received: Array<{ workspaceId?: string; state: string; suppressed?: boolean }> = [];
    result.current.subscribeActivityNotification((event) => received.push({
      workspaceId: event.workspaceId, state: event.state, suppressed: event.notificationSuppressed,
    }));
    rerender({ workspaceId: "project-b" });

    act(() => {
      emitNativeAgentState({ sessionId: "backend-1", state: "idle", ruleId: "prompt", manifestId: "omo", isSnapshot: true });
    });
    expect(Object.values(getWorkspaceSnapshot("project-a")?.activityBySessionId ?? {})[0]).toMatchObject({
      state: "done", agentType: "omo", seen: true, notificationSuppressed: true,
    });
    expect(result.current.unreadBadgeCount).toBe(0);

    act(() => {
      emitNativeAgentState({ sessionId: "backend-1", state: "working", ruleId: "run", manifestId: "omo" });
      emitNativeAgentState({ sessionId: "backend-1", state: "blocked", ruleId: "approval", manifestId: "omo" });
    });
    expect(Object.values(getWorkspaceSnapshot("project-a")?.activityBySessionId ?? {})[0]).toMatchObject({
      state: "waiting", seen: false, notificationSuppressed: false,
    });
    expect(result.current.unreadBadgeCount).toBe(1);
    expect(received.filter((event) => event.state === "waiting" && event.suppressed !== true)).toHaveLength(1);
  });

  it("routes parked project edges and bells immediately without replay on project switch", async () => {
    vi.spyOn(document, "hasFocus").mockReturnValue(true);
    const svc = services();
    const { result, rerender } = renderHook(({ workspaceId }) => useWorkspaceStore({ workspaceId, initialWorktrees: [worktree], services: svc }),
      { initialProps: { workspaceId: "project-a" } });
    await act(async () => { await result.current.openTab(worktree); });
    const received: string[] = [];
    const bells = vi.fn();
    result.current.subscribeActivityNotification((event) => received.push(`${event.workspaceId}:${event.previousState}:${event.state}`));
    result.current.subscribeTerminalBell(bells);
    rerender({ workspaceId: "project-b" });
    act(() => {
      emitNativeAgentState({ sessionId: "backend-1", state: "working", ruleId: "test", manifestId: "omo" });
      emitNativeAgentState({ sessionId: "backend-1", state: "idle", ruleId: "test", manifestId: "omo" });
      emitNativeBell({ sessionId: "backend-1", count: 1 });
    });
    expect(Object.values(getWorkspaceSnapshot("project-a")?.activityBySessionId ?? {})[0]?.seen).toBe(false);
    expect(received).toEqual(["project-a:undefined:working", "project-a:working:done"]);
    expect(bells).toHaveBeenCalledTimes(1);
    rerender({ workspaceId: "project-a" });
    expect(received).toHaveLength(2);
  });

  it("turns a native title event addressed by BACKEND session id into tab activity", async () => {
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services: services() }));

    let tabId = "";
    await act(async () => {
      const opened = await result.current.openTab(worktree);
      if (!opened) throw new Error("expected openTab to return a tab id");
      tabId = opened;
    });

    await waitFor(() => expect(nativeListeners.title.size).toBeGreaterThan(0));

    act(() => {
      emitNativeTitle({ sessionId: "backend-1", title: "\u280b codex: running tests" });
    });

    expect(result.current.tabActivity[tabId]).toMatchObject({ hasWorking: true });
    expect(result.current.activityNotificationTargets).toHaveLength(1);
    expect(result.current.activityNotificationTargets[0]).toMatchObject({
      tabId,
      state: "working",
      agentLabel: "Codex",
    });
  });

  it("ignores a native title event for a backend session no local session owns", async () => {
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services: services() }));

    await act(async () => {
      await result.current.openTab(worktree);
    });
    await waitFor(() => expect(nativeListeners.title.size).toBeGreaterThan(0));

    act(() => {
      emitNativeTitle({ sessionId: "backend-does-not-exist", title: "\u280b omo: working" });
    });

    expect(result.current.activityNotificationTargets).toHaveLength(0);
  });

  it("delivers a native bell to subscribers with the LOCAL session id and its tab id", async () => {
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services: services() }));

    let tabId = "";
    await act(async () => {
      const opened = await result.current.openTab(worktree);
      if (!opened) throw new Error("expected openTab to return a tab id");
      tabId = opened;
    });

    const openedTab = result.current.state.layout.tabs.find((candidate) => candidate.id === tabId);
    const localSessionId = openedTab && openedTab.kind !== "browser" && openedTab.kind !== "file" && openedTab.kind !== "changes" ? openedTab.sessionId : "";
    expect(localSessionId).not.toBe("");

    await waitFor(() => expect(nativeListeners.bell.size).toBeGreaterThan(0));

    const received: Array<[string, string]> = [];
    let unsubscribe = () => undefined as void;
    act(() => {
      unsubscribe = result.current.subscribeTerminalBell((sessionId, bellTabId) => {
        received.push([sessionId, bellTabId]);
      });
    });

    act(() => {
      emitNativeBell({ sessionId: "backend-1", count: 1 });
    });

    expect(received).toEqual([[localSessionId, tabId]]);
    expect(localSessionId).not.toBe("backend-1");

    act(() => {
      unsubscribe();
      emitNativeBell({ sessionId: "backend-1", count: 2 });
    });

    expect(received).toHaveLength(1);
  });

  it("marks a finished session's activity as seen when native focus event is emitted for its backend session", async () => {
    const { result } = renderHook(() => useWorkspaceStore({ initialWorktrees: [worktree], services: services() }));

    let tab1Id = "";
    await act(async () => {
      const opened = await result.current.openTab(worktree);
      if (!opened) throw new Error("expected openTab to return a tab id");
      tab1Id = opened;
    });

    const tab1 = result.current.state.layout.tabs.find((candidate) => candidate.id === tab1Id);
    const session1Id = tab1 && tab1.kind !== "browser" && tab1.kind !== "file" && tab1.kind !== "changes" ? tab1.sessionId : "";
    expect(session1Id).not.toBe("");

    // Open a second tab so tab1 is inactive (backgrounded)
    await act(async () => {
      await result.current.openTab(worktree);
    });

    await waitFor(() => expect(nativeListeners.focus.size).toBeGreaterThan(0));

    // Agent finishes in tab1 while backgrounded -> unseen done activity
    act(() => {
      emitNativeAgentState({ sessionId: "backend-1", state: "working", ruleId: "r1", manifestId: "omo" });
      emitNativeAgentState({ sessionId: "backend-1", state: "idle", ruleId: "r2", manifestId: "omo" });
    });

    expect(result.current.state.activityBySessionId?.[session1Id]?.state).toBe("done");
    expect(result.current.state.activityBySessionId?.[session1Id]?.seen).toBeFalsy();

    // Clicking / focusing the pane emits native focus with the backend session ID
    act(() => {
      emitNativeFocus("backend-1");
    });

    expect(result.current.state.activityBySessionId?.[session1Id]?.seen).toBe(true);
  });

  it("clears a pane's attention when the user interacts with it without re-navigating", async () => {
    vi.spyOn(document, "hasFocus").mockReturnValue(false);
    const { result } = renderHook(() => useWorkspaceStore({ workspaceId: "interact", initialWorktrees: [worktree], services: services() }));
    await act(async () => { await result.current.openTab(worktree); });
    act(() => {
      emitNativeAgentState({ sessionId: "backend-1", state: "working", ruleId: "r1", manifestId: "omo" });
      emitNativeAgentState({ sessionId: "backend-1", state: "idle", ruleId: "r2", manifestId: "omo" });
    });
    const sessionId = Object.keys(result.current.state.activityBySessionId ?? {})[0];
    expect(result.current.state.activityBySessionId?.[sessionId]?.seen).toBe(false);

    // Typing into the already-active pane is the only signal; no tab or pane navigation happens.
    act(() => {
      window.dispatchEvent(new CustomEvent("ferryx:session-interacted", { detail: { sessionId } }));
    });

    expect(result.current.state.activityBySessionId?.[sessionId]?.seen).toBe(true);
  });

  it("marks a parked workspace's session seen through markSessionActivitySeen", async () => {
    vi.spyOn(document, "hasFocus").mockReturnValue(false);
    const { result } = renderHook(() => useWorkspaceStore({ workspaceId: "mounted", initialWorktrees: [worktree], services: services() }));
    await act(async () => { await result.current.openTab(worktree); });
    act(() => {
      emitNativeAgentState({ sessionId: "backend-1", state: "working", ruleId: "r1", manifestId: "omo" });
      emitNativeAgentState({ sessionId: "backend-1", state: "idle", ruleId: "r2", manifestId: "omo" });
    });
    const sessionId = Object.keys(result.current.state.activityBySessionId ?? {})[0];

    act(() => { result.current.markSessionActivitySeen(sessionId, "mounted"); });

    expect(result.current.state.activityBySessionId?.[sessionId]?.seen).toBe(true);
    expect(getWorkspaceSnapshot("mounted")?.activityBySessionId?.[sessionId]?.seen).toBe(true);
  });

  it.each([
    ["nobody touched the app recently", -120_000],
    ["the user just interacted", 0],
  ] as const)("on a focused OS window, treats the active pane's completion as observed directly even when %s", async (_label, offsetMs) => {
    vi.spyOn(document, "hasFocus").mockReturnValue(true);
    noteObservationInteraction(Date.now() + offsetMs);
    const { result } = renderHook(() => useWorkspaceStore({ workspaceId: `observe${offsetMs}`, initialWorktrees: [worktree], services: services() }));
    await act(async () => { await result.current.openTab(worktree); });
    act(() => {
      emitNativeAgentState({ sessionId: "backend-1", state: "working", ruleId: "r1", manifestId: "omo" });
      emitNativeAgentState({ sessionId: "backend-1", state: "idle", ruleId: "r2", manifestId: "omo" });
    });
    expect(Object.values(result.current.state.activityBySessionId ?? {})[0]?.seen).toBe(true);
    expect(result.current.unreadBadgeCount).toBe(0);
  });

  it("preserves independent terminal bell unread when quiet snapshot arrives", async () => {
    vi.spyOn(document, "hasFocus").mockReturnValue(false);
    const { result } = renderHook(() => useWorkspaceStore({ workspaceId: "bell-test", initialWorktrees: [worktree], services: services() }));
    let tabId = "";
    await act(async () => {
      const opened = await result.current.openTab(worktree);
      if (!opened) throw new Error("expected openTab to return tabId");
      tabId = opened;
    });

    // Agent finishes
    act(() => {
      emitNativeAgentState({ sessionId: "backend-1", state: "working", ruleId: "r1", manifestId: "omo" });
      emitNativeAgentState({ sessionId: "backend-1", state: "idle", ruleId: "r2", manifestId: "omo" });
    });
    expect(result.current.unreadBadgeCount).toBe(1);

    // Later terminal bell marks tab unread
    act(() => {
      result.current.markTabUnread(tabId);
    });
    expect(result.current.unreadBadgeCount).toBe(1);

    // Replay quiet idle snapshot for backend-1
    act(() => {
      emitNativeAgentState({ sessionId: "backend-1", state: "idle", ruleId: "r2", manifestId: "omo", isSnapshot: true });
    });
    // Bell unread must be preserved!
    expect(result.current.unreadBadgeCount).toBe(1);
    expect(result.current.state.unreadTabIds[tabId]).toBe(true);
  });

  it("syncs store focus to clicked pane when native focus event is emitted for its backend session", async () => {
    const testServices = services();
    const { result } = renderHook(() =>
      useWorkspaceStore({ initialWorktrees: [worktree], services: testServices }),
    );

    let tabId = "";
    await act(async () => {
      const opened = await result.current.openTab(worktree);
      if (!opened) throw new Error("expected openTab to return tabId");
      tabId = opened;
    });

    await waitFor(() => expect(nativeListeners.focus.size).toBeGreaterThan(0));

    const initialTabLayout = result.current.state.layout.layoutsByTabId[tabId];
    const primaryLeafId = initialTabLayout.activeLeafId!;

    await act(async () => {
      await result.current.splitPane(tabId, primaryLeafId, "horizontal");
    });

    const splitTabLayout = result.current.state.layout.layoutsByTabId[tabId];
    const secondaryLeafId = splitTabLayout.activeLeafId!;
    expect(secondaryLeafId).not.toBe(primaryLeafId);

    const secondarySessionId = splitTabLayout.sessionIdsByLeafId[secondaryLeafId];
    const secondarySession = result.current.state.sessions[secondarySessionId];
    const secondaryBackendSessionId = secondarySession?.backendSessionId;
    expect(secondaryBackendSessionId).toBeDefined();

    // Focus primary leaf so secondary is not active
    act(() => {
      result.current.focusPane(tabId, primaryLeafId);
    });
    expect(result.current.state.layout.layoutsByTabId[tabId]?.activeLeafId).toBe(primaryLeafId);

    // Emitting native focus for secondary leaf's backend session must update activeLeafId and activeTabId
    act(() => {
      emitNativeFocus(secondaryBackendSessionId!);
    });

    expect(result.current.state.layout.layoutsByTabId[tabId]?.activeLeafId).toBe(secondaryLeafId);
    expect(result.current.state.layout.activeTabId).toBe(tabId);
  });

  it("ignores native focus events for sessions parked in a non-active worktree layout", async () => {
    const featureWorktree: Worktree = { ...worktree, path: "/repo/feature" };
    const { result } = renderHook(() =>
      useWorkspaceStore({ initialWorktrees: [worktree, featureWorktree], services: services() }),
    );

    let tabId = "";
    await act(async () => {
      const opened = await result.current.openTab(worktree);
      if (!opened) throw new Error("expected openTab to return tabId");
      tabId = opened;
    });
    await waitFor(() => expect(nativeListeners.focus.size).toBeGreaterThan(0));

    const tabLayout = result.current.state.layout.layoutsByTabId[tabId];
    const sessionId = tabLayout.sessionIdsByLeafId[tabLayout.activeLeafId!];
    const backendSessionId = result.current.state.sessions[sessionId]?.backendSessionId;
    expect(backendSessionId).toBeDefined();

    // Switching to the second worktree parks the root layout (with our session) underneath.
    await act(async () => {
      await result.current.ensureTabForWorktree(featureWorktree);
    });
    expect(result.current.state.activeWorktreePath).toBe(featureWorktree.path);

    // A stale in-flight native focus for the parked session must NOT navigate back to it.
    act(() => {
      emitNativeFocus(backendSessionId!);
    });

    expect(result.current.state.activeWorktreePath).toBe(featureWorktree.path);
  });

  it("dispatches ferryx:session-interacted with activeSessionId upon ACTIVATE_TAB, FOCUS_PANE, and SELECT_WORKTREE", async () => {
    const featureWorktree: Worktree = { ...worktree, path: "/repo/feature" };
    const { result } = renderHook(() =>
      useWorkspaceStore({ initialWorktrees: [worktree, featureWorktree], services: services() }),
    );

    let tab1 = "";
    await act(async () => {
      tab1 = (await result.current.openTab(worktree))!;
      await result.current.openTab(worktree);
    });

    const interacted: string[] = [];
    const listener = (event: Event) => {
      const detail = (event as CustomEvent<{ sessionId?: string }>).detail;
      if (detail?.sessionId) interacted.push(detail.sessionId);
    };
    window.addEventListener("ferryx:session-interacted", listener);

    try {
      // 1. ACTIVATE_TAB navigation
      interacted.length = 0;
      act(() => {
        result.current.activateTab(tab1);
      });
      const tab1Obj = result.current.state.layout.tabs.find((t) => t.id === tab1);
      const tab1Session = tab1Obj && "sessionId" in tab1Obj ? tab1Obj.sessionId : undefined;
      expect(interacted).toContain(tab1Session);

      // 2. FOCUS_PANE navigation after split
      const primaryLeafId = result.current.state.layout.layoutsByTabId[tab1].activeLeafId!;
      await act(async () => {
        await result.current.splitPane(tab1, primaryLeafId, "horizontal");
      });
      const splitLayout = result.current.state.layout.layoutsByTabId[tab1];
      const secondaryLeafId = splitLayout.activeLeafId!;
      const secondarySession = splitLayout.sessionIdsByLeafId[secondaryLeafId];

      interacted.length = 0;
      act(() => {
        result.current.focusPane(tab1, primaryLeafId);
      });
      // Primary pane focused: acknowledges tab1Session, does NOT acknowledge sibling secondarySession
      expect(interacted).toContain(tab1Session);
      expect(interacted).not.toContain(secondarySession);

      interacted.length = 0;
      act(() => {
        result.current.focusPane(tab1, secondaryLeafId);
      });
      // Secondary pane focused: acknowledges secondarySession, does NOT acknowledge sibling tab1Session
      expect(interacted).toContain(secondarySession);
      expect(interacted).not.toContain(tab1Session);

      // 3. SELECT_WORKTREE navigation: returns to worktree where tab1 had secondaryLeafId focused
      await act(async () => {
        await result.current.ensureTabForWorktree(featureWorktree);
      });
      interacted.length = 0;
      act(() => {
        result.current.dispatchWorkspaceAction({ type: "SELECT_WORKTREE", path: worktree.path });
      });
      expect(interacted).toEqual([secondarySession]);
    } finally {
      window.removeEventListener("ferryx:session-interacted", listener);
    }
  });
});
