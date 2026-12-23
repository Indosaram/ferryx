// Where an agent attached to a browser tab lands: a split beside the pane that shows the
// browser, adopting the live backend session the spawn created (nothing is spawned or closed
// here). Pure functions over the workspace state; `App.tsx` dispatches the result.

import { isPairedProxySessionId } from "../lib/remoteProject";
import type { LayoutState, TerminalSession, WorktreeIdentity } from "../lib/types";
import { collectLeafIds } from "./paneTree";
import type { WorkspaceAction, WorkspaceState } from "./workspaceStore";

/** The layout tab and leaf that render `browserId` in the visible layout, if any. */
export function findBrowserLeaf(layout: LayoutState, browserId: string): { tabId: string; leafId: string } | null {
  if (!browserId) return null;
  for (const tab of layout.tabs) {
    const tabLayout = layout.layoutsByTabId?.[tab.id];
    if (!tabLayout) continue;
    for (const leafId of collectLeafIds(tabLayout.root)) {
      const content = tabLayout.contentsByLeafId?.[leafId];
      if (content?.kind !== "browser") continue;
      if ((content.browser?.browserId ?? content.browserId ?? "") === browserId) return { tabId: tab.id, leafId };
    }
  }
  return null;
}

export type AttachedAgentPlacementInput = {
  backendSessionId: string;
  agent: string;
  cwd: string;
  workspaceId: string;
  /** From `describeTerminal`, when known. */
  incarnation?: string | null;
  targetEpoch?: string | null;
  worktree?: WorktreeIdentity | null;
};

/**
 * The SPLIT_PANE that puts the attached agent's live session beside `target`. `null` when this
 * window already shows the session or the target tab is gone.
 */
export function planAttachedAgentSplit(
  state: WorkspaceState,
  target: { tabId: string; leafId: string },
  input: AttachedAgentPlacementInput,
  identity: { frontendSessionId: string; newLeafId: string },
): Extract<WorkspaceAction, { type: "SPLIT_PANE" }> | null {
  const sessions = Object.values(state.sessions);
  if (sessions.some((session) => session.backendSessionId === input.backendSessionId)) return null;
  if (!state.layout.tabs.some((tab) => tab.id === target.tabId)) return null;
  // A pane of the same worktree supplies the identity the new pane shares with it.
  const sibling = sessions.find((session) => (session.worktreePath ?? session.cwd) === input.cwd) ?? null;
  // A sibling's epoch may name another daemon than the paired machine a proxy pane is bound to.
  const daemonEpoch = isPairedProxySessionId(input.backendSessionId) ? input.targetEpoch : sibling?.daemonEpoch;
  const session: TerminalSession = {
    id: identity.frontendSessionId,
    cwd: input.cwd,
    worktreePath: sibling?.worktreePath ?? input.cwd,
    workspaceId: input.workspaceId,
    worktree: input.worktree ?? sibling?.worktree ?? null,
    backendSessionId: input.backendSessionId,
    agentType: input.agent,
    ...(daemonEpoch ? { daemonEpoch } : {}),
    ...(input.incarnation ? { incarnation: input.incarnation } : {}),
    lifecycle: "working",
  };
  return {
    type: "SPLIT_PANE",
    tabId: target.tabId,
    targetLeafId: target.leafId,
    direction: "horizontal",
    position: "second",
    newLeafId: identity.newLeafId,
    session,
  };
}
