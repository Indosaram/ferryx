import { describe, expect, it } from "vitest";
import type { WorkspaceState } from "../state/workspaceStore";
import { collectLeafIds } from "../state/paneTree";
import { deserializeWorkspaceState, serializeWorkspaceState, WORKSPACE_SESSION_VERSION } from "./sessionPersistence";
import type { PersistedTab, TerminalSession } from "./types";

const MAIN = "/workspace/main";

function session(id: string, backendSessionId: string): TerminalSession {
  return { id, cwd: MAIN, worktreePath: MAIN, workspaceId: "default", worktree: null, backendSessionId, lifecycle: "working" };
}

function workspaceState(): WorkspaceState {
  return {
    worktrees: [{ path: MAIN, head: "123456", branch: "main", bare: false, detached: false, locked: null, prunable: null }],
    activeWorktreePath: MAIN,
    sessions: {
      "sess-1": session("sess-1", "backend-1"),
      "sess-2": session("sess-2", "backend-2"),
      "sess-3": session("sess-3", "backend-3"),
    },
    unreadTabIds: {},
    unreadWorktreePaths: {},
    activityBySessionId: {},
    layout: {
      tabs: [
        { id: "tab-1", label: "one", sessionId: "sess-1" },
        { id: "tab-2", label: "two", sessionId: "sess-2" },
      ],
      primaryTabId: "tab-1",
      secondaryTabId: null,
      split: "none",
      nestedSplit: null,
      activeTabId: "tab-1",
      layoutsByTabId: {
        "tab-1": {
          root: { type: "leaf", leafId: "leaf-1" },
          activeLeafId: "leaf-1",
          expandedLeafId: null,
          sessionIdsByLeafId: { "leaf-1": "sess-1" },
        },
        "tab-2": {
          root: {
            type: "split",
            direction: "vertical",
            ratio: 0.5,
            first: { type: "leaf", leafId: "leaf-2a" },
            second: { type: "leaf", leafId: "leaf-2b" },
          },
          activeLeafId: "leaf-2a",
          expandedLeafId: null,
          sessionIdsByLeafId: { "leaf-2a": "sess-2", "leaf-2b": "sess-3" },
        },
      },
    },
  };
}

const retiredChanges = { workspaceId: "default", worktreePath: MAIN, worktree: null };

/**
 * A v3 snapshot written before the Changes pane was retired: an active Changes tab, a terminal
 * split whose second side is a Changes pane, and a Changes tab that carries its own pane tree.
 */
function legacySnapshot() {
  const saved = serializeWorkspaceState("default", MAIN, workspaceState());
  const layout = saved.workspaces.default.layout;
  const [tabOne, tabTwo] = layout.tabs;
  const terminal = tabTwo.terminal!;
  const splitTabTwo: PersistedTab = {
    ...tabTwo,
    terminal: {
      ...terminal,
      paneTree: { type: "split", direction: "horizontal", ratio: 0.6, first: terminal.paneTree, second: { type: "leaf", leafId: "leaf-chg" } },
      sessionIdsByLeafId: { ...terminal.sessionIdsByLeafId, "leaf-chg": "" },
      contentsByLeafId: { ...(terminal.contentsByLeafId ?? {}), "leaf-chg": { kind: "changes" } },
    },
  };
  const changesTab: PersistedTab = { id: "changes-tab", kind: "changes", label: "Changes", pinned: false, changes: retiredChanges };
  const changesWithTree: PersistedTab = {
    id: "changes-tree",
    kind: "changes",
    label: "Changes",
    changes: retiredChanges,
    paneTree: { type: "leaf", leafId: "leaf-changes:changes-tree" },
    sessionIdsByLeafId: { "leaf-changes:changes-tree": "" },
    contentsByLeafId: { "leaf-changes:changes-tree": { kind: "changes" } },
  };
  layout.tabs = [tabOne, changesTab, splitTabTwo, changesWithTree];
  layout.activeTabId = "changes-tab";
  return saved;
}

describe("restoring sessions saved with the retired Changes pane", () => {
  it("drops Changes tabs and panes and keeps every terminal bound to its session", () => {
    const saved = legacySnapshot();
    expect(saved.version).toBe(WORKSPACE_SESSION_VERSION);

    const restored = deserializeWorkspaceState("default", saved, ["backend-1", "backend-2", "backend-3"])!;
    const { layout } = restored;

    expect(layout.tabs.map((tab) => tab.id)).toEqual(["tab-1", "tab-2"]);
    // The active Changes tab is gone; the tab that took its place is active, as after a close.
    expect(layout.activeTabId).toBe("tab-2");
    expect(layout.tabs[0]).toMatchObject({ kind: "terminal", sessionId: "sess-1" });
    expect(layout.layoutsByTabId["tab-1"].sessionIdsByLeafId).toEqual({ "leaf-1": "sess-1" });

    // The terminal|changes split collapsed to its terminal side with leaf and session identity intact.
    const two = layout.layoutsByTabId["tab-2"];
    expect(two.root).toEqual({
      type: "split",
      direction: "vertical",
      ratio: 0.5,
      first: { type: "leaf", leafId: "leaf-2a" },
      second: { type: "leaf", leafId: "leaf-2b" },
    });
    expect(two.sessionIdsByLeafId).toEqual({ "leaf-2a": "sess-2", "leaf-2b": "sess-3" });

    // No blank pane: every remaining leaf of every tab has content, and none is a Changes pane.
    for (const tab of layout.tabs) {
      const tabLayout = layout.layoutsByTabId[tab.id];
      for (const leafId of collectLeafIds(tabLayout.root)) {
        expect(tabLayout.contentsByLeafId?.[leafId]).toMatchObject({ kind: "terminal" });
      }
    }
    expect(Object.keys(restored.sessions).sort()).toEqual(["sess-1", "sess-2", "sess-3"]);
  });

  it("never writes the Changes kind back", () => {
    const restored = deserializeWorkspaceState("default", legacySnapshot(), ["backend-1", "backend-2", "backend-3"])!;
    const resaved = JSON.stringify(serializeWorkspaceState("default", MAIN, restored));

    expect(resaved).not.toContain('"kind":"changes"');
    expect(resaved).not.toContain('"changes":');
  });
});
