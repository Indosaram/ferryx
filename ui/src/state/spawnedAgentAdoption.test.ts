import { describe, expect, it } from "vitest";

import type { AgentSpawnedEvent } from "../lib/agentSpawned";
import { createLayoutState } from "./layout";
import { collectLeafIds, type PaneNode } from "./paneTree";
import { planSpawnedAgentAdoption, workspaceReducer, type WorkspaceState } from "./workspaceStore";

const WORKSPACE = "spawn-ws";

function fixture(): WorkspaceState {
  let state: WorkspaceState = {
    workspaceId: WORKSPACE,
    worktrees: [{ path: "/repo", head: "abc", branch: "main", bare: false, detached: false, locked: null, prunable: null }],
    activeWorktreePath: "/repo",
    sessions: {}, layout: createLayoutState(), 
  };
  state = workspaceReducer(state, { type: "ADD_TAB_WITH_SESSION",
    tab: { id: "tab-parent", label: "parent", sessionId: "parent" },
    session: { id: "parent", cwd: "/repo", worktreePath: "/repo", workspaceId: WORKSPACE, backendSessionId: "backend-parent", worktree: null, lifecycle: "working" },
  });
  return state;
}

function spawned(overrides: Partial<AgentSpawnedEvent> = {}): AgentSpawnedEvent {
  return {
    sessionId: "backend-child",
    parentSessionId: "backend-parent",
    depth: 1,
    workspaceId: WORKSPACE,
    cwd: "/repo",
    agent: "claude",
    name: "helper",
    daemonEpoch: "7",
    ...overrides,
  };
}

const identity = { incarnation: "inc-1", targetEpoch: null, frontendSessionId: "child", newLeafId: "leaf-child" };

function parentLeafId(state: WorkspaceState): string {
  const layout = state.layout.layoutsByTabId?.["tab-parent"];
  if (!layout) throw new Error("the parent tab has no pane layout");
  const leaf = Object.entries(layout.sessionIdsByLeafId).find(([, sessionId]) => sessionId === "parent");
  if (!leaf) throw new Error("the parent has no leaf");
  return leaf[0];
}

describe("a terminal a remote device opened", () => {
  const event = {
    sessionId: "pty-phone", parentSessionId: null, depth: 0, workspaceId: "ws", agent: null, name: null,
    daemonEpoch: "1", remoteTerminal: true,
  };
  const identity = { incarnation: null, targetEpoch: null, frontendSessionId: "session-new", newLeafId: "pane-new" };
  const state = {
    workspaceId: "ws", sessions: {}, layout: { tabs: [], layoutsByTabId: {} },
    worktrees: [{ path: "/repo" }, { path: "/repo/feature" }],
  } as unknown as Parameters<typeof planSpawnedAgentAdoption>[0];

  it("adds a tab in its own worktree, or the first one when the host names no directory", () => {
    const backend = { sessionId: "pty-phone", daemonEpoch: "1", incarnation: null };

    expect(planSpawnedAgentAdoption(state, { ...event, cwd: "/repo/feature" }, identity))
      .toEqual({ kind: "tab", worktreePath: "/repo/feature", backend });
    expect(planSpawnedAgentAdoption(state, { ...event, cwd: null }, identity))
      .toEqual({ kind: "tab", worktreePath: "/repo", backend });
    expect(planSpawnedAgentAdoption(state, { ...event, cwd: "/elsewhere" }, identity)).toBeNull();
  });
});

describe("spawned agent adoption", () => {
  it("adds the spawned pane as a split beside the parent leaf, attached to the live backend session", () => {
    const state = fixture();
    const parentLeaf = parentLeafId(state);
    const plan = planSpawnedAgentAdoption(state, spawned(), identity);
    expect(plan?.kind).toBe("split");
    if (plan?.kind !== "split") return;
    const next = workspaceReducer(state, plan.action);

    const layout = next.layout.layoutsByTabId?.["tab-parent"];
    expect(layout).toBeDefined();
    const root = layout!.root as PaneNode;
    expect(root.type).toBe("split");
    if (root.type !== "split") return;
    // The parent keeps its leaf; the child is its direct sibling, to the right.
    expect(root.direction).toBe("horizontal");
    expect(root.first).toMatchObject({ type: "leaf", leafId: parentLeaf });
    expect(root.second).toMatchObject({ type: "leaf", leafId: "leaf-child" });
    expect(collectLeafIds(root)).toEqual([parentLeaf, "leaf-child"]);
    expect(layout!.sessionIdsByLeafId["leaf-child"]).toBe("child");

    expect(next.sessions.child).toMatchObject({
      backendSessionId: "backend-child",
      workspaceId: WORKSPACE,
      worktreePath: "/repo",
      agentType: "claude",
      daemonEpoch: "7",
      incarnation: "inc-1",
    });
    // Adoption never touches the parent's own session.
    expect(next.sessions.parent).toEqual(state.sessions.parent);
  });

  it("binds a paired proxy child to its machine's epoch, or to none when that is unknown", () => {
    const event = spawned({ sessionId: "daemon-session:child" });
    const epochOf = (targetEpoch: string | null) => {
      const plan = planSpawnedAgentAdoption(fixture(), event, { ...identity, targetEpoch });
      if (plan?.kind !== "split") throw new Error("expected a split");
      return plan.action.session?.daemonEpoch;
    };
    expect(epochOf("3")).toBe("3");
    expect(epochOf(null)).toBeUndefined();
  });

  it("leaves a pane this window already shows, an unknown parent, a root spawn and another project alone", () => {
    const state = fixture();
    const plan = planSpawnedAgentAdoption(state, spawned(), identity);
    if (plan?.kind !== "split") throw new Error("expected a split");
    const shown = workspaceReducer(state, plan.action);
    expect(planSpawnedAgentAdoption(shown, spawned(), { ...identity, frontendSessionId: "again" })).toBeNull();
    expect(planSpawnedAgentAdoption(state, spawned({ parentSessionId: "backend-elsewhere" }), identity)).toBeNull();
    expect(planSpawnedAgentAdoption(state, spawned({ parentSessionId: null }), identity)).toBeNull();
    expect(planSpawnedAgentAdoption(state, spawned({ workspaceId: "other-ws" }), identity)).toBeNull();
  });
});
