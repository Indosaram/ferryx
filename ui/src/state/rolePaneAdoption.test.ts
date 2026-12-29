import { describe, expect, it } from "vitest";

import type { TerminalSession, TerminalSessionSummary, Worktree } from "../lib/types";
import { owningWorktree, planRolePaneAdoption, type RolePaneCandidate } from "./rolePaneAdoption";
import { roleCandidates } from "./useRolePanes";
import type { WorkspaceState } from "./workspaceStore";

const worktree = (path: string): Worktree => ({ path, head: "abc", branch: null, bare: false, detached: false, locked: null, prunable: null });

function state(sessions: Record<string, Partial<TerminalSession>> = {}, tabs: { id: string; sessionId: string }[] = []): WorkspaceState {
  return {
    worktrees: [worktree("/repo"), worktree("/repo/.ferryx-worktrees/ws/feature")],
    activeWorktreePath: "/repo",
    sessions,
    layout: {
      tabs: tabs.map((tab) => ({ ...tab, kind: "terminal", label: "tab" })),
      activeTabId: tabs[0]?.id ?? null,
      layoutsByTabId: {},
    },
  } as unknown as WorkspaceState;
}

const supervisor = (backendSessionId: string, path = "/repo"): RolePaneCandidate => ({
  backendSessionId,
  rolePane: { role: "supervisor" },
  path,
  daemonEpoch: "e1",
  incarnation: "i1",
});

const none = { hidden: new Set<string>(), liveBackendIds: new Set<string>() };

describe("planRolePaneAdoption", () => {
  it("opens the supervisor pinned and labelled Supervisor under its project, carrying its role", () => {
    const plan = planRolePaneAdoption(state(), supervisor("b1"), { ...none, liveBackendIds: new Set(["b1"]) });
    expect(plan).toEqual({
      worktree: worktree("/repo"),
      backend: { sessionId: "b1", daemonEpoch: "e1", incarnation: "i1", rolePane: { role: "supervisor" } },
      label: "Supervisor",
      pinned: true,
      replaceTabIds: [],
    });
  });

  it("opens a channel pane unpinned under the deepest worktree, labelled with its channel", () => {
    const plan = planRolePaneAdoption(state(), {
      ...supervisor("b2", "/repo/.ferryx-worktrees/ws/feature/sub"),
      rolePane: { role: "channel", name: "slack:#ops" },
    }, none);
    expect(plan?.worktree.path).toBe("/repo/.ferryx-worktrees/ws/feature");
    expect(plan?.label).toBe("slack:#ops");
    expect(plan?.pinned).toBe(false);
  });

  it("opens a pane exactly once: a tab already showing it is not opened again", () => {
    const snapshot = state({ s1: { backendSessionId: "b1", rolePane: { role: "supervisor" } } }, [{ id: "t1", sessionId: "s1" }]);
    expect(planRolePaneAdoption(snapshot, supervisor("b1"), { ...none, liveBackendIds: new Set(["b1"]) })).toBeNull();
  });

  it("leaves a hidden pane hidden", () => {
    expect(planRolePaneAdoption(state(), supervisor("b1"), { ...none, hidden: new Set(["supervisor"]) })).toBeNull();
  });

  it("replaces the tab of a supervisor whose process ended instead of adding a row", () => {
    const snapshot = state({ s1: { backendSessionId: "old", rolePane: { role: "supervisor" } } }, [{ id: "t1", sessionId: "s1" }]);
    const plan = planRolePaneAdoption(snapshot, supervisor("new"), { ...none, liveBackendIds: new Set(["new"]) });
    expect(plan?.replaceTabIds).toEqual(["t1"]);
    expect(plan?.backend.sessionId).toBe("new");
  });

  it("does not open a second supervisor while the shown one still runs", () => {
    const snapshot = state({ s1: { backendSessionId: "old", rolePane: { role: "supervisor" } } }, [{ id: "t1", sessionId: "s1" }]);
    expect(planRolePaneAdoption(snapshot, supervisor("new"), { ...none, liveBackendIds: new Set(["old", "new"]) })).toBeNull();
  });

  it("does not open a worker or job outside this window's worktrees", () => {
    expect(planRolePaneAdoption(state(), { ...supervisor("b1", "/elsewhere"), rolePane: { role: "worker", name: "w" } }, none)).toBeNull();
    expect(planRolePaneAdoption(state(), { ...supervisor("b1"), path: null, rolePane: { role: "job", name: "j" } }, none)).toBeNull();
    expect(owningWorktree(state().worktrees, null)).toBeNull();
  });

  it("opens the supervisor and a channel pane from the hub's own folder under the main worktree", () => {
    // The owner session runs in the home folder (or its memory home), which no project holds.
    expect(planRolePaneAdoption(state(), supervisor("b1", "/Users/me"), none)).toMatchObject({ worktree: worktree("/repo"), pinned: true });
    const channel = { ...supervisor("b2", "/Users/me"), rolePane: { role: "channel" as const, name: "slack:#ops" } };
    expect(planRolePaneAdoption(state(), channel, none)?.worktree.path).toBe("/repo");
  });

  it("does not open a pane another project of this window already shows", () => {
    expect(planRolePaneAdoption(state(), supervisor("b1", "/Users/me"), { ...none, shownElsewhere: new Set(["b1"]) })).toBeNull();
  });
});

describe("roleCandidates", () => {
  it("lists running role panes only and ignores what an older daemon sent without a role", () => {
    const live = [
      { sessionId: "b1", worktreePath: "/repo", running: true, rolePane: { role: "supervisor" }, daemonEpoch: "e", incarnation: "i" },
      { sessionId: "b2", worktreePath: "/repo", running: false, rolePane: { role: "worker", name: "w" } },
      { sessionId: "b3", worktreePath: "/repo", running: true },
    ] as unknown as TerminalSessionSummary[];
    expect(roleCandidates(live)).toEqual([
      { backendSessionId: "b1", rolePane: { role: "supervisor" }, path: "/repo", daemonEpoch: "e", incarnation: "i" },
    ]);
  });
});
