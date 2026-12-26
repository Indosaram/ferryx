import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const tauriMocks = vi.hoisted(() => ({
  isTauri: false,
  getAttentionSnapshot: vi.fn(async () => EMPTY_ATTENTION_SNAPSHOT),
  onAttentionSnapshotUpdated: vi.fn(async () => () => undefined),
}));

const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", async (importOriginal) => ({
  ...await importOriginal<typeof import("@tauri-apps/api/core")>(),
  invoke,
}));

vi.mock("./tauri", () => ({
  isTauriRuntime: () => tauriMocks.isTauri,
  getAttentionSnapshot: () => tauriMocks.getAttentionSnapshot(),
  onAttentionSnapshotUpdated: () => tauriMocks.onAttentionSnapshotUpdated(),
}));

import { EMPTY_ATTENTION_SNAPSHOT, type AttentionSnapshot } from "./attentionTypes";
import {
  getAttentionSnapshot,
  overlayAttentionOnPaneActivity,
  overlayAttentionOnTabSummaries,
  overlayAttentionOnWorktreeSummaries,
  resetAttentionStoreForTests,
  setAttentionSnapshotForTests,
  subscribeAttentionSnapshot,
} from "./attentionStore";
import { resetPairedSessionOwnersForTest, resolvePairedSessionOwners, subscribePairedSessionOwners } from "./pairedSessionOwners";

function makeSnapshot(revision: number, kind: "approval" | "completed" | "bell" | "failed" = "completed"): AttentionSnapshot {
  const item = {
    key: { type: "session" as const, hostId: "local", backendSessionId: "b-1" },
    kind,
    shelf: kind === "completed" || kind === "bell" ? ("center" as const) : ("stage" as const),
    status: { type: "active" as const },
    title: "Test",
    body: "Body",
    episodeId: `ep-${revision}`,
    workspaceLabel: "ferryx",
    worktreeLabel: "main",
    agentLabel: "Claude",
    target: { type: "session" as const, hostId: "local", backendSessionId: "b-1", workspaceHint: "ws-1" },
    promptAction: null,
    createdAtMs: 1000,
    updatedAtMs: 1000 + revision,
    turnDurationMs: null,
    bannerShown: true,
    muted: false,
  };
  return {
    revision,
    items: [item],
    stage: item.shelf === "stage" ? [item] : [],
    center: item.shelf === "center" ? [item] : [],
    counts: {
      dockBadge: 1,
      trayCount: 1,
      inboxStage: item.shelf === "stage" ? 1 : 0,
      inboxCenter: item.shelf === "center" ? 1 : 0,
      supervisorNeedsYou: item.shelf === "stage" ? 1 : 0,
      worktreesBadge: 1,
      mailBadge: 0,
    },
    chattyPrompt: null,
    mutedSessions: [],
  };
}

describe("attentionStore", () => {
  beforeEach(() => {
    tauriMocks.isTauri = false;
    vi.clearAllMocks();
  });

  afterEach(() => {
    vi.unstubAllEnvs();
    resetAttentionStoreForTests();
    resetPairedSessionOwnersForTest();
  });

  it("lays the owner's attention over a paired pane once its proxy id is resolved", async () => {
    const sessions = {
      s1: { id: "s1", cwd: "/wt", workspaceId: "ws-1", backendSessionId: "daemon-session:p1" },
    } as unknown as Record<string, import("./types").TerminalSession>;
    const snapshot = makeSnapshot(5, "failed");
    expect(overlayAttentionOnPaneActivity(snapshot, sessions, {}).s1).toBeUndefined();

    invoke.mockResolvedValue("b-1");
    const resolved = new Promise<void>((resolve) => {
      const unsubscribe = subscribePairedSessionOwners(() => { unsubscribe(); resolve(); });
    });
    resolvePairedSessionOwners(["daemon-session:p1"]);
    await resolved;
    expect(overlayAttentionOnPaneActivity(snapshot, sessions, {}).s1).toMatchObject({ failed: true, seen: false });
  });

  it("marks a paired pane, its tab and its worktree for a bell stored under the proxy id", async () => {
    const sessions = {
      s1: { id: "s1", cwd: "/wt", workspaceId: "ws-1", backendSessionId: "daemon-session:p1" },
    } as unknown as Record<string, import("./types").TerminalSession>;
    const base = makeSnapshot(5, "bell");
    const snapshot = {
      ...base,
      items: base.items.map((item) => ({
        ...item,
        key: { type: "session" as const, hostId: "local", backendSessionId: "daemon-session:p1" },
      })),
    };
    invoke.mockResolvedValue("b-1");
    const resolved = new Promise<void>((resolve) => {
      const unsubscribe = subscribePairedSessionOwners(() => { unsubscribe(); resolve(); });
    });
    resolvePairedSessionOwners(["daemon-session:p1"]);
    await resolved;

    expect(overlayAttentionOnPaneActivity(snapshot, sessions, {}).s1).toMatchObject({ seen: false });
    const layout = { tabs: [{ id: "t1", sessionId: "s1" }] } as unknown as import("./types").LayoutState;
    expect(overlayAttentionOnTabSummaries(snapshot, layout, sessions, {}).t1).toMatchObject({ hasUnread: true });
    const worktrees = [{ path: "/wt" }] as unknown as import("./types").Worktree[];
    expect(overlayAttentionOnWorktreeSummaries(snapshot, worktrees, sessions, {})["/wt"]).toMatchObject({ hasUnread: true });
  });

  it("notifies external subscribers on snapshot updates and resets cleanly", () => {
    const listener = vi.fn();
    const stop = subscribeAttentionSnapshot(listener);
    expect(getAttentionSnapshot()).toEqual(EMPTY_ATTENTION_SNAPSHOT);

    setAttentionSnapshotForTests(makeSnapshot(3, "completed"));
    expect(listener).toHaveBeenCalledTimes(1);
    expect(getAttentionSnapshot().revision).toBe(3);

    resetAttentionStoreForTests();
    expect(getAttentionSnapshot()).toEqual(EMPTY_ATTENTION_SNAPSHOT);
    stop();
  });

  it("clears stale local done state when Rust snapshot revision > 0 has no active item", () => {
    const sessions = {
      s1: {
        id: "s1",
        cwd: "/wt",
        workspaceId: "ws-1",
        backendSessionId: "b-1",
      },
    } as unknown as Record<string, import("./types").TerminalSession>;

    const overlaid = overlayAttentionOnPaneActivity(
      { ...EMPTY_ATTENTION_SNAPSHOT, revision: 2 },
      sessions,
      {
        s1: { state: "done", title: "Done", isAgent: true, seen: false },
      },
    );
    expect(overlaid.s1?.seen).toBe(true);
  });

  it("keeps live local working state ahead of completed snapshot items", () => {
    const sessions = {
      s1: {
        id: "s1",
        cwd: "/wt",
        workspaceId: "ws-1",
        backendSessionId: "b-1",
      },
    } as unknown as Record<string, import("./types").TerminalSession>;

    const overlaid = overlayAttentionOnPaneActivity(
      makeSnapshot(4, "completed"),
      sessions,
      {
        s1: { state: "working", title: "Working", isAgent: true },
      },
    );
    expect(overlaid.s1?.state).toBe("working");
  });

  it("does not invoke desktop attention snapshot IPC in native mobile shell (isTauriRuntime=true, isMobileCompanion=true)", () => {
    tauriMocks.isTauri = true;
    vi.stubEnv("VITE_FERRYX_MOBILE", "1");

    const stop = subscribeAttentionSnapshot(() => undefined);
    expect(tauriMocks.getAttentionSnapshot).not.toHaveBeenCalled();
    expect(tauriMocks.onAttentionSnapshotUpdated).not.toHaveBeenCalled();
    stop();
  });

  it("normalizes Windows backslash, verbatim prefix, trailing slash, and drive-case paths in overlayAttentionOnWorktreeSummaries", () => {
    const worktrees = [
      { path: "C:\\Users\\Sook\\ferryx", head: "abc", branch: "main" },
      { path: "D:/Projects/Repo/", head: "def", branch: "feat" },
    ] as unknown as readonly import("./types").Worktree[];

    const sessions = {
      s1: {
        id: "s1",
        cwd: "\\\\?\\c:\\users\\sook\\ferryx\\",
        worktreePath: "\\\\?\\c:\\users\\sook\\ferryx\\",
        workspaceId: "ws-1",
        backendSessionId: "b-1",
      },
      s2: {
        id: "s2",
        cwd: "d:\\projects\\repo",
        workspaceId: "ws-1",
        backendSessionId: "b-2",
      },
    } as unknown as Record<string, import("./types").TerminalSession>;

    const baseSnap = makeSnapshot(5, "approval");
    const item2 = {
      ...baseSnap.items[0],
      key: { type: "session" as const, hostId: "local", backendSessionId: "b-2" },
      kind: "completed" as const,
      shelf: "center" as const,
    };
    const snapshot: AttentionSnapshot = {
      ...baseSnap,
      items: [baseSnap.items[0], item2],
      stage: [baseSnap.items[0]],
      center: [item2],
    };

    const overlaid = overlayAttentionOnWorktreeSummaries(snapshot, worktrees, sessions, {});
    expect(overlaid["C:\\Users\\Sook\\ferryx"]).toMatchObject({
      hasWaiting: true,
      waitingCount: 1,
    });
    expect(overlaid["D:/Projects/Repo/"]).toMatchObject({
      hasDone: true,
      doneCount: 1,
      hasUnread: true,
    });
  });

  it("replaces stale local counts and clears outcome=error on partial ack and full ack when revision > 0", () => {
    const sessions = {
      s1: { id: "s1", cwd: "/wt", worktreePath: "/wt", workspaceId: "ws-1", backendSessionId: "b-1" },
      s2: { id: "s2", cwd: "/wt", worktreePath: "/wt", workspaceId: "ws-1", backendSessionId: "b-2" },
    } as unknown as Record<string, import("./types").TerminalSession>;
    const layout = {
      tabs: [{ id: "tab-1", sessionId: "s1" }],
      layoutsByTabId: {
        "tab-1": { sessionIdsByLeafId: { l1: "s1", l2: "s2" } },
      },
    } as unknown as import("./types").LayoutState;
    const worktrees = [{ path: "/wt" }] as unknown as readonly import("./types").Worktree[];

    const staleLocal = {
      workingCount: 0,
      runningCount: 0,
      hasWorking: false,
      waitingCount: 1,
      doneCount: 1,
      failedCount: 1,
      hasWaiting: true,
      hasDone: true,
      hasUnread: true,
      hasFailed: true,
      outcome: "error" as const,
    };

    // Partial ack: failed item b-1 was acknowledged in Rust; only completed item b-2 remains.
    const partialBase = makeSnapshot(6, "completed");
    const partialSnap: AttentionSnapshot = {
      ...partialBase,
      items: [{ ...partialBase.items[0], key: { type: "session", hostId: "local", backendSessionId: "b-2" } }],
      center: [{ ...partialBase.items[0], key: { type: "session", hostId: "local", backendSessionId: "b-2" } }],
    };

    const tabPartial = overlayAttentionOnTabSummaries(partialSnap, layout, sessions, { "tab-1": staleLocal });
    expect(tabPartial["tab-1"]).toMatchObject({
      waitingCount: 0,
      failedCount: 0,
      doneCount: 1,
      hasWaiting: false,
      hasFailed: false,
      hasDone: true,
      hasUnread: true,
    });
    expect(tabPartial["tab-1"]?.outcome).toBeUndefined();

    const wtPartial = overlayAttentionOnWorktreeSummaries(partialSnap, worktrees, sessions, { "/wt": staleLocal });
    expect(wtPartial["/wt"]).toMatchObject({
      waitingCount: 0,
      failedCount: 0,
      doneCount: 1,
      hasWaiting: false,
      hasFailed: false,
      hasDone: true,
      hasUnread: true,
    });
    expect(wtPartial["/wt"]?.outcome).toBeUndefined();

    // Full ack: no items remain, revision > 0 must also clear stale outcome="error".
    const emptySnap: AttentionSnapshot = { ...EMPTY_ATTENTION_SNAPSHOT, revision: 7 };
    const tabCleared = overlayAttentionOnTabSummaries(emptySnap, layout, sessions, { "tab-1": staleLocal });
    expect(tabCleared["tab-1"]).toMatchObject({
      waitingCount: 0,
      failedCount: 0,
      doneCount: 0,
      hasWaiting: false,
      hasFailed: false,
      hasDone: false,
      hasUnread: false,
    });
    expect(tabCleared["tab-1"]?.outcome).toBeUndefined();

    const wtCleared = overlayAttentionOnWorktreeSummaries(emptySnap, worktrees, sessions, { "/wt": staleLocal });
    expect(wtCleared["/wt"]).toMatchObject({
      waitingCount: 0,
      failedCount: 0,
      doneCount: 0,
      hasWaiting: false,
      hasFailed: false,
      hasDone: false,
      hasUnread: false,
    });
    expect(wtCleared["/wt"]?.outcome).toBeUndefined();
  });

  it("overlays attention onto tabs from inactive worktreeLayouts", () => {
    const sessions = {
      s1: { id: "s1", cwd: "/wt-active", workspaceId: "ws-1", backendSessionId: "b-1" },
      s2: { id: "s2", cwd: "/wt-inactive", workspaceId: "ws-1", backendSessionId: "b-2" },
    } as unknown as Record<string, import("./types").TerminalSession>;
    const activeLayout = {
      tabs: [{ id: "tab-active", sessionId: "s1" }],
      layoutsByTabId: { "tab-active": { sessionIdsByLeafId: { l1: "s1" } } },
    } as unknown as import("./types").LayoutState;
    const inactiveLayout = {
      tabs: [{ id: "tab-inactive", sessionId: "s2" }],
      layoutsByTabId: { "tab-inactive": { sessionIdsByLeafId: { l2: "s2" } } },
    } as unknown as import("./types").LayoutState;

    const baseSnap = makeSnapshot(8, "approval");
    const inactiveItem = {
      ...baseSnap.items[0],
      key: { type: "session" as const, hostId: "local", backendSessionId: "b-2" },
    };
    const snapshot: AttentionSnapshot = {
      ...baseSnap,
      items: [inactiveItem],
      stage: [inactiveItem],
      center: [],
    };

    const overlaid = overlayAttentionOnTabSummaries(
      snapshot,
      activeLayout,
      sessions,
      {},
      { "/wt-inactive": inactiveLayout },
    );
    expect(overlaid["tab-inactive"]).toMatchObject({
      waitingCount: 1,
      hasWaiting: true,
    });
  });

  it("normalizes plain Windows UNC and verbatim UNC worktree paths identically", () => {
    const worktrees = [
      { path: "\\\\server\\share\\repo", head: "abc", branch: "main" },
      { path: "\\\\?\\UNC\\FILESRV\\Team\\App\\", head: "def", branch: "feat" },
    ] as unknown as readonly import("./types").Worktree[];
    const sessions = {
      s1: {
        id: "s1",
        cwd: "\\\\?\\UNC\\SERVER\\Share\\Repo\\",
        worktreePath: "\\\\?\\UNC\\SERVER\\Share\\Repo\\",
        workspaceId: "ws-1",
        backendSessionId: "b-1",
      },
      s2: {
        id: "s2",
        cwd: "\\\\filesrv\\team\\app",
        worktreePath: "\\\\filesrv\\team\\app",
        workspaceId: "ws-1",
        backendSessionId: "b-2",
      },
    } as unknown as Record<string, import("./types").TerminalSession>;

    const baseSnap = makeSnapshot(9, "failed");
    const item2 = {
      ...baseSnap.items[0],
      key: { type: "session" as const, hostId: "local", backendSessionId: "b-2" },
      kind: "completed" as const,
      shelf: "center" as const,
    };
    const snapshot: AttentionSnapshot = {
      ...baseSnap,
      items: [baseSnap.items[0], item2],
      stage: [baseSnap.items[0]],
      center: [item2],
    };

    const overlaid = overlayAttentionOnWorktreeSummaries(snapshot, worktrees, sessions, {});
    expect(overlaid["\\\\server\\share\\repo"]).toMatchObject({
      hasFailed: true,
      failedCount: 1,
      waitingCount: 1,
      outcome: "error",
    });
    expect(overlaid["\\\\?\\UNC\\FILESRV\\Team\\App\\"]).toMatchObject({
      hasDone: true,
      doneCount: 1,
      hasUnread: true,
    });
  });
});
