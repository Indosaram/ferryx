import { afterEach, describe, expect, it } from "vitest";

import {
  getAttentionSnapshot,
  overlayAttentionOnPaneActivity,
  overlayAttentionOnTabSummaries,
  overlayAttentionOnWorktreeSummaries,
  resetAttentionStoreForTests,
  setAttentionSnapshotForTests,
} from "../lib/attentionStore";
import type { AttentionItem, AttentionSnapshot } from "../lib/attentionTypes";
import { backendSessionIdOf, groupOf } from "../lib/supervisorPanel/sessionAttention";
import type { LayoutState, TerminalSession, TerminalTab, Worktree } from "../lib/types";

const worktree: Worktree = {
  path: "/repo/main",
  head: "abc",
  branch: "refs/heads/main",
  bare: false,
  detached: false,
  locked: null,
  prunable: null,
};

function makeItem(
  backendSessionId: string,
  kind: AttentionItem["kind"],
  updatedAtMs = 1,
): AttentionItem {
  return {
    key: { type: "session", hostId: "local", backendSessionId },
    kind,
    shelf: kind === "completed" || kind === "bell" ? "center" : "stage",
    status: { type: "active" },
    title: backendSessionId,
    body: "repo / main",
    episodeId: `ep-${backendSessionId}-${updatedAtMs}`,
    workspaceLabel: "repo",
    worktreeLabel: "main",
    agentLabel: "Claude",
    target: { type: "session", hostId: "local", backendSessionId, workspaceHint: "ws" },
    promptAction: null,
    createdAtMs: 1,
    updatedAtMs,
    turnDurationMs: null,
    bannerShown: true,
    muted: false,
  };
}

function snapshotOf(revision: number, items: AttentionItem[]): AttentionSnapshot {
  const stage = items.filter((item) => item.status.type === "active" && item.shelf === "stage");
  const center = items.filter((item) => item.status.type === "active" && item.shelf === "center");
  return {
    revision,
    items,
    stage,
    center,
    counts: {
      dockBadge: stage.length + center.length,
      trayCount: stage.length + center.length,
      inboxStage: stage.length,
      inboxCenter: center.length,
      supervisorNeedsYou: stage.length,
      worktreesBadge: stage.length + center.length,
      mailBadge: 0,
    },
    chattyPrompt: null,
    mutedSessions: [],
  };
}

afterEach(() => {
  resetAttentionStoreForTests();
});

describe("groupOf & sessionAttention helpers", () => {
  it("reads the daemon group and maps only an older peer's state", () => {
    expect(groupOf({ attention: { group: "seen" }, state: "waiting", seen: false })).toBe("seen");
    expect(groupOf({ state: "blocked" })).toBe("needsYou");
    expect(groupOf({ state: "waiting", seen: false })).toBe("needsYou");
    expect(groupOf({ state: "done", seen: false })).toBe("unread");
    expect(groupOf({ state: "done", seen: true })).toBe("seen");
    expect(groupOf({ state: "working" })).toBe("working");
    expect(groupOf({})).toBe("seen");
  });

  it("extracts the backend id from plain and relay session refs", () => {
    expect(backendSessionIdOf("local:b1")).toBe("b1");
    expect(backendSessionIdOf("https://relay.example/host/m1:b2")).toBe("b2");
  });
});

describe("badge & surface projection from Rust AttentionSnapshot", () => {
  const sessions: Record<string, TerminalSession> = {
    s1: { id: "s1", cwd: worktree.path, worktreePath: worktree.path, workspaceId: "ws", worktree: { wsId: "ws", slug: "main" }, backendSessionId: "b1", lifecycle: "working" },
    s2: { id: "s2", cwd: worktree.path, worktreePath: worktree.path, workspaceId: "ws", worktree: { wsId: "ws", slug: "main" }, backendSessionId: "b2", lifecycle: "working" },
    s3: { id: "s3", cwd: worktree.path, worktreePath: worktree.path, workspaceId: "ws", worktree: { wsId: "ws", slug: "main" }, backendSessionId: "b3", lifecycle: "working" },
  };
  const tabs: TerminalTab[] = [
    { id: "tab-1", label: "1", sessionId: "s1" },
    { id: "tab-2", label: "2", sessionId: "s2" },
    { id: "tab-3", label: "3", sessionId: "s3" },
  ];
  const layout: LayoutState = {
    tabs,
    activeTabId: "tab-1",
    layoutsByTabId: Object.fromEntries(
      tabs.map((tab) => [
        tab.id,
        {
          root: { type: "leaf" as const, leafId: `leaf-${tab.id}` },
          activeLeafId: `leaf-${tab.id}`,
          expandedLeafId: null,
          sessionIdsByLeafId: { [`leaf-${tab.id}`]: tab.sessionId },
        },
      ]),
    ),
  };

  it("projects Rust stage & center items onto pane, tab, and worktree indicators", () => {
    const snap = snapshotOf(2, [
      makeItem("b1", "approval", 10),
      makeItem("b2", "completed", 11),
    ]);
    setAttentionSnapshotForTests(snap);

    expect(getAttentionSnapshot().counts.dockBadge).toBe(2);
    const panes = overlayAttentionOnPaneActivity(snap, sessions, {});
    expect(panes.s1).toMatchObject({ state: "waiting", seen: false });
    expect(panes.s2).toMatchObject({ state: "done", seen: false });
    expect(panes.s3).toBeUndefined();

    const tabSummaries = overlayAttentionOnTabSummaries(snap, layout, sessions, {});
    expect(tabSummaries["tab-1"]?.waitingCount).toBe(1);
    expect(tabSummaries["tab-2"]?.hasUnread).toBe(true);

    const wtSummaries = overlayAttentionOnWorktreeSummaries(snap, [worktree], sessions, {});
    expect(wtSummaries[worktree.path]?.waitingCount).toBe(1);
    expect(wtSummaries[worktree.path]?.hasUnread).toBe(true);
  });

  it("keeps live local working state ahead of stale done items and clears acknowledged items", () => {
    const workingLocal = {
      s3: { state: "working" as const, title: "Running", isAgent: true },
    };
    const snap = snapshotOf(3, [makeItem("b3", "completed", 5)]);
    const panes = overlayAttentionOnPaneActivity(snap, sessions, workingLocal);
    expect(panes.s3?.state).toBe("working");

    const clearedSnap = snapshotOf(4, []);
    const clearedPanes = overlayAttentionOnPaneActivity(clearedSnap, sessions, {
      s2: { state: "done", title: "Done", isAgent: true, seen: false },
    });
    expect(clearedPanes.s2?.seen).toBe(true);
  });
});
