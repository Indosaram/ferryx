import { Profiler, useMemo, useRef, useState } from "react";
import { act, cleanup, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { AttentionBySessionId } from "../lib/attentionGroup";
import type { LayoutState, NativeTerminalAgentStatePayload, NativeTerminalBellPayload, NativeTerminalTitlePayload, TerminalSession, Worktree } from "../lib/types";
import { TerminalSplitView } from "../components/TerminalSplitView";
import { clearHmrWorkspaceState } from "./hmrWorkspaceState";
import { clearWorkspaceSnapshot } from "./workspaceSnapshotCache";
import { selectPaneActivityBySessionId, useWorkspaceStore, type WorkspaceServices, type WorkspaceState } from "./workspaceStore";

/**
 * One pane's title or agent report must re-render that pane and its tab strip, never the sibling
 * panes of the same visible split: with a dozen agents updating titles, re-rendering every pane per
 * report is what kept the GUI main thread busy.
 */
const nativeListeners = vi.hoisted(() => ({
  title: new Set<(payload: NativeTerminalTitlePayload) => void>(),
  bell: new Set<(payload: NativeTerminalBellPayload) => void>(),
  agentState: new Set<(payload: NativeTerminalAgentStatePayload) => void>(),
}));

const paneRenders = vi.hoisted(() => ({ bySessionId: {} as Record<string, number> }));

vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({ startDragging: vi.fn() }),
}));

vi.mock("../lib/tauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../lib/tauri")>()),
  isTauriRuntime: () => false,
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
  onNativeTerminalFocus: vi.fn(async () => () => undefined),
  discoverAgentProviderSession: vi.fn(async () => null),
  getSupervisorPanel: vi.fn(async () => ({ decisions: [], handling: [], sessions: [], log: [], rules: [], paused: false, setupRequired: true })),
  onSupervisorPanelEvent: vi.fn(async () => () => undefined),
}));

vi.mock("../components/TerminalPane", () => ({
  TerminalPane: ({ session }: { session: TerminalSession }) => {
    paneRenders.bySessionId[session.id] = (paneRenders.bySessionId[session.id] ?? 0) + 1;
    return <div data-testid="terminal-pane" data-session-id={session.id} />;
  },
}));

const WORKSPACE_ID = "selective-render";

const worktree: Worktree = {
  path: "/repo/main",
  head: "abc123",
  branch: "refs/heads/ferryx/ws-main/main",
  bare: false,
  detached: false,
  locked: null,
  prunable: null,
};

function services(): WorkspaceServices {
  return {
    ensureTerminalEvents: vi.fn(async () => undefined),
    spawnTerminal: vi.fn(async () => "backend-unused"),
    getTerminalCwd: vi.fn(async () => worktree.path),
    closeTerminal: vi.fn(async () => undefined),
    waitForTerminalExit: vi.fn(async () => undefined),
  };
}

function session(id: string, backendSessionId: string, agentType?: string): TerminalSession {
  return {
    id,
    ...(agentType ? { agentType } : {}),
    cwd: worktree.path,
    worktreePath: worktree.path,
    workspaceId: WORKSPACE_ID,
    worktree: { wsId: "ws-main", slug: "main" },
    backendSessionId,
    lifecycle: "working",
  };
}

/** One visible tab split into three panes, plus a hidden second tab. */
function splitLayout(): LayoutState {
  return {
    tabs: [
      { id: "tab-split", label: "Split", sessionId: "session-1" },
      { id: "tab-other", label: "Other", sessionId: "session-4" },
    ],
    activeTabId: "tab-split",
    layoutsByTabId: {
      "tab-split": {
        root: {
          type: "split",
          direction: "horizontal",
          ratio: 0.5,
          first: { type: "leaf", leafId: "leaf-1" },
          second: {
            type: "split",
            direction: "vertical",
            ratio: 0.5,
            first: { type: "leaf", leafId: "leaf-2" },
            second: { type: "leaf", leafId: "leaf-3" },
          },
        },
        activeLeafId: "leaf-1",
        expandedLeafId: null,
        sessionIdsByLeafId: { "leaf-1": "session-1", "leaf-2": "session-2", "leaf-3": "session-3" },
      },
      "tab-other": {
        root: { type: "leaf", leafId: "leaf-4" },
        activeLeafId: "leaf-4",
        expandedLeafId: null,
        sessionIdsByLeafId: { "leaf-4": "session-4" },
      },
    },
  };
}

type Store = ReturnType<typeof useWorkspaceStore>;

function Harness({ handle, onSplitCommit }: { handle: { current: Store | null }; onSplitCommit: () => void }) {
  const [workspaceServices] = useState(services);
  const store = useWorkspaceStore({ workspaceId: WORKSPACE_ID, initialWorktrees: [worktree], services: workspaceServices });
  handle.current = store;
  // The same projection App draws pane frames from.
  const paneActivityRef = useRef<ReturnType<typeof selectPaneActivityBySessionId>>(undefined);
  const paneActivity = useMemo(() => {
    const next = selectPaneActivityBySessionId(store.state, store.attentionBySessionId, paneActivityRef.current);
    paneActivityRef.current = next;
    return next;
    // eslint-disable-next-line react-hooks/exhaustive-deps -- reads only sessions and activity.
  }, [store.state.sessions, store.state.activityBySessionId, store.attentionBySessionId]);
  return (
    <Profiler id="terminal-split" onRender={onSplitCommit}>
      <TerminalSplitView
        layout={store.state.layout}
        sessions={store.state.sessions}
        unreadTabIds={store.state.unreadTabIds}
        activityByTabId={store.tabActivity}
        activityBySessionId={paneActivity}
        onActivateTab={store.activateTab}
        onFocusPane={store.focusPane}
        onSplitPane={store.splitPane}
        onClosePane={store.closePane}
        onSetRatio={store.setPaneRatio}
        onSwapPanes={store.swapPanes}
      />
    </Profiler>
  );
}

function emitTitle(payload: NativeTerminalTitlePayload): void {
  for (const listener of nativeListeners.title) listener(payload);
}

function emitAgentState(payload: NativeTerminalAgentStatePayload): void {
  for (const listener of nativeListeners.agentState) listener(payload);
}

async function mountSplit() {
  const handle: { current: Store | null } = { current: null };
  const commits = { count: 0 };
  render(<Harness handle={handle} onSplitCommit={() => { commits.count += 1; }} />);
  await waitFor(() => {
    expect(nativeListeners.title.size).toBeGreaterThan(0);
    expect(nativeListeners.agentState.size).toBeGreaterThan(0);
  });
  const store = () => {
    if (!handle.current) throw new Error("store not mounted");
    return handle.current;
  };
  act(() => {
    const current = store().state;
    store().dispatchWorkspaceAction({
      type: "RESTORE_WORKSPACE",
      state: {
        ...current,
        layout: splitLayout(),
        sessions: {
          "session-1": session("session-1", "backend-1"),
          "session-2": session("session-2", "backend-2"),
          // Already identified, so the report below changes activity only, not the session.
          "session-3": session("session-3", "backend-3", "omo"),
          "session-4": session("session-4", "backend-4"),
        },
      },
    });
  });
  expect(screen.getAllByTestId("terminal-pane").map((pane) => pane.dataset.sessionId)).toEqual(
    expect.arrayContaining(["session-1", "session-2", "session-3"]),
  );
  return { store, commits };
}

function resetCounts(commits: { count: number }): void {
  paneRenders.bySessionId = {};
  commits.count = 0;
}

describe("workspace store selective re-rendering", () => {
  beforeEach(() => {
    nativeListeners.title.clear();
    nativeListeners.bell.clear();
    nativeListeners.agentState.clear();
    clearWorkspaceSnapshot();
    clearHmrWorkspaceState();
    localStorage.clear();
    paneRenders.bySessionId = {};
  });

  afterEach(() => {
    cleanup();
  });

  it("re-renders only the reporting pane and its tab strip on a title update, not the split siblings", async () => {
    const { store, commits } = await mountSplit();
    resetCounts(commits);

    act(() => emitTitle({ sessionId: "backend-2", title: "⠋ omo: generating code changes" }));

    expect(store().state.activityBySessionId?.["session-2"]?.state).toBe("working");
    // The status dot of the split's tab now spins, so the update reached the tab strip.
    const splitTab = screen.getByText("Split").closest('[role="tab"]') as HTMLElement;
    expect(splitTab.querySelector('[data-status-state="working"]')).not.toBeNull();
    // The split view committed, and inside it only the reporting pane rendered.
    expect(commits.count).toBeGreaterThan(0);
    expect(paneRenders.bySessionId["session-2"] ?? 0).toBeGreaterThan(0);
    expect(paneRenders.bySessionId["session-1"] ?? 0).toBe(0);
    expect(paneRenders.bySessionId["session-3"] ?? 0).toBe(0);
    expect(paneRenders.bySessionId["session-4"] ?? 0).toBe(0);
  });

  it("re-renders only the reporting pane on an agent state report", async () => {
    const { commits } = await mountSplit();
    resetCounts(commits);

    act(() => emitAgentState({ sessionId: "backend-3", state: "working", ruleId: "", manifestId: "omo" }));

    expect(paneRenders.bySessionId["session-3"] ?? 0).toBeGreaterThan(0);
    expect(paneRenders.bySessionId["session-1"] ?? 0).toBe(0);
    expect(paneRenders.bySessionId["session-2"] ?? 0).toBe(0);
  });

  it("commits nothing when a report leaves the workspace state unchanged", async () => {
    const { commits } = await mountSplit();
    act(() => emitTitle({ sessionId: "backend-2", title: "⠋ omo: generating code changes" }));
    resetCounts(commits);

    act(() => emitTitle({ sessionId: "backend-2", title: "⠋ omo: generating code changes" }));

    expect(commits.count).toBe(0);
    expect(paneRenders.bySessionId).toEqual({});
  });
});

describe("selectPaneActivityBySessionId", () => {
  function state(activityBySessionId: WorkspaceState["activityBySessionId"]): WorkspaceState {
    return {
      workspaceId: WORKSPACE_ID,
      worktrees: [worktree],
      activeWorktreePath: worktree.path,
      sessions: {
        "session-1": session("session-1", "backend-1"),
        "session-2": session("session-2", "backend-2"),
      },
      layout: { tabs: [], activeTabId: null, layoutsByTabId: {} },
      unreadTabIds: {},
      unreadWorktreePaths: {},
      activityBySessionId,
    };
  }

  // The daemon attention map is rebuilt from every panel frame, so its entries are new objects
  // with the same content on each read.
  function attention(): AttentionBySessionId {
    return {
      [`${WORKSPACE_ID}\0backend-1`]: { group: "working" },
      [`${WORKSPACE_ID}\0backend-2`]: { group: "working" },
    };
  }

  it("keeps an unchanged pane's entry identity while a sibling's activity changes", () => {
    const first = state({
      "session-1": { state: "working", title: "one", isAgent: true },
      "session-2": { state: "working", title: "two", isAgent: true },
    });
    const initial = selectPaneActivityBySessionId(first, attention(), undefined);
    const repeated = selectPaneActivityBySessionId(first, attention(), initial);
    expect(repeated?.["session-1"]).toBe(initial?.["session-1"]);
    expect(repeated?.["session-2"]).toBe(initial?.["session-2"]);

    const changed = selectPaneActivityBySessionId(state({
      ...first.activityBySessionId,
      "session-2": { state: "working", title: "two, renamed", isAgent: true },
    }), attention(), repeated);
    expect(changed?.["session-1"]).toBe(initial?.["session-1"]);
    expect(changed?.["session-2"]).not.toBe(initial?.["session-2"]);
    expect(changed?.["session-2"]?.title).toBe("two, renamed");
  });

  it("returns the raw activity map when the daemon judges no session", () => {
    const raw = state({ "session-1": { state: "done", title: "one", isAgent: false } });
    expect(selectPaneActivityBySessionId(raw, {}, undefined)).toBe(raw.activityBySessionId);
  });
});
