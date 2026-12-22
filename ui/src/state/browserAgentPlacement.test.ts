import { describe, expect, it } from "vitest";

import { findBrowserLeaf, planAttachedAgentSplit } from "./browserAgentPlacement";
import type { WorkspaceState } from "./workspaceStore";

function stateWithBrowserSplit(): WorkspaceState {
  return {
    workspaceId: "ws-1",
    activeWorktreePath: "/repo",
    worktrees: [],
    sessions: {
      "session:term": {
        id: "session:term",
        cwd: "/repo",
        worktreePath: "/repo",
        workspaceId: "ws-1",
        worktree: null,
        backendSessionId: "backend-term",
        daemonEpoch: "epoch-1",
        lifecycle: "working",
      },
    },
    layout: {
      activeTabId: "tab-a",
      tabs: [{ id: "tab-a", kind: "terminal", label: "repo", sessionId: "session:term" }],
      layoutsByTabId: {
        "tab-a": {
          root: {
            type: "split",
            direction: "horizontal",
            ratio: 0.5,
            first: { type: "leaf", leafId: "leaf-term" },
            second: { type: "leaf", leafId: "leaf-browser" },
          },
          activeLeafId: "leaf-term",
          sessionIdsByLeafId: { "leaf-term": "session:term" },
          contentsByLeafId: { "leaf-browser": { kind: "browser", browserId: "browser-1", url: "https://a.test" } },
        },
      },
    },
  } as unknown as WorkspaceState;
}

describe("attached agent placement", () => {
  it("finds the pane that shows the browser and nothing for an unknown one", () => {
    const state = stateWithBrowserSplit();
    expect(findBrowserLeaf(state.layout, "browser-1")).toEqual({ tabId: "tab-a", leafId: "leaf-browser" });
    expect(findBrowserLeaf(state.layout, "browser-2")).toBeNull();
    expect(findBrowserLeaf(state.layout, "")).toBeNull();
  });

  it("binds a paired proxy to its machine's epoch instead of the sibling's", () => {
    const epochOf = (targetEpoch: string | null) => planAttachedAgentSplit(
      stateWithBrowserSplit(),
      { tabId: "tab-a", leafId: "leaf-browser" },
      { backendSessionId: "daemon-session:agent", agent: "claude", cwd: "/repo", workspaceId: "ws-1", targetEpoch },
      { frontendSessionId: "session:agent", newLeafId: "leaf-agent" },
    )?.session?.daemonEpoch;
    expect(epochOf("3")).toBe("3");
    expect(epochOf(null)).toBeUndefined();
  });

  it("splits the live agent session beside the browser pane with its worktree identity", () => {
    const state = stateWithBrowserSplit();
    const action = planAttachedAgentSplit(
      state,
      { tabId: "tab-a", leafId: "leaf-browser" },
      { backendSessionId: "backend-agent", agent: "claude", cwd: "/repo", workspaceId: "ws-1", incarnation: "inc-1" },
      { frontendSessionId: "session:agent", newLeafId: "leaf-agent" },
    );
    expect(action).toMatchObject({
      type: "SPLIT_PANE",
      tabId: "tab-a",
      targetLeafId: "leaf-browser",
      direction: "horizontal",
      position: "second",
      newLeafId: "leaf-agent",
      session: {
        id: "session:agent",
        backendSessionId: "backend-agent",
        agentType: "claude",
        worktreePath: "/repo",
        workspaceId: "ws-1",
        daemonEpoch: "epoch-1",
        incarnation: "inc-1",
        lifecycle: "working",
      },
    });
  });

  it("does not adopt a session twice or into a tab that is gone", () => {
    const state = stateWithBrowserSplit();
    const ids = { frontendSessionId: "s", newLeafId: "l" };
    const input = { backendSessionId: "backend-term", agent: "claude", cwd: "/repo", workspaceId: "ws-1" };
    expect(planAttachedAgentSplit(state, { tabId: "tab-a", leafId: "leaf-browser" }, input, ids)).toBeNull();
    expect(
      planAttachedAgentSplit(state, { tabId: "tab-gone", leafId: "x" }, { ...input, backendSessionId: "new" }, ids),
    ).toBeNull();
  });
});
