import { isLiveBackendSession, type WorkspaceState } from "../state/workspaceStore";
import { runningAgentSessionIds } from "./closeGuard";
import { owningBackendSessionId } from "./pairedSessionOwners";
import { isOpenElsewhere } from "./recoveryReasonCopy";
import { isPairedProxySessionId } from "./remoteProject";
import { staticTabLabel } from "./tabTitle";
import { toIpcError } from "./tauri";
import { isTerminalTab, type TerminalSession, type Worktree } from "./types";

type PaneState = Pick<WorkspaceState, "sessions" | "layout" | "worktreeLayouts" | "activityBySessionId">;
type Pane = TerminalSession & { backendSessionId: string };

/**
 * The user's panes in `worktree`. The supervisor's panes are never among them: no layout holds one,
 * so none is counted or ended here.
 */
function panesIn(state: PaneState, worktree: Worktree): Pane[] {
  return Object.values(state.sessions).filter((session): session is Pane => Boolean(session.backendSessionId)
    && session.workspaceId === worktree.workspaceId && (session.worktreePath ?? session.cwd) === worktree.path);
}

function paneName(state: PaneState, session: Pane): string {
  for (const layout of [state.layout, ...Object.values(state.worktreeLayouts ?? {})]) {
    const tab = layout.tabs.filter(isTerminalTab).find((candidate) => candidate.sessionId === session.id
      || Object.values(layout.layoutsByTabId[candidate.id]?.sessionIdsByLeafId ?? {}).includes(session.id));
    if (tab) return staticTabLabel(tab);
  }
  return session.backendSessionId;
}

/** Whether `session` is the owner's session `holder`, or its owner's id is not known here yet. */
function mayHold(session: Pane, holder: string): boolean {
  const owner = owningBackendSessionId(session.id, session.backendSessionId);
  return owner === holder || session.ownerSessionId === holder
    || (!session.ownerSessionId && isPairedProxySessionId(owner));
}

/**
 * The live terminals and running agents {@link endWorktreePanes} would end, and how many of those
 * terminals are known to be in use on another device.
 */
export function countWorktreePanes(
  states: readonly PaneState[], worktree: Worktree,
): { terminals: number; agents: number; elsewhere: number } {
  const terminals = new Set<string>();
  const agents = new Set<string>();
  const elsewhere = new Set<string>();
  for (const state of states) {
    const running = runningAgentSessionIds(state);
    for (const session of panesIn(state, worktree)) {
      if (isLiveBackendSession(session)) {
        terminals.add(session.backendSessionId);
        if (isOpenElsewhere(session)) elsewhere.add(session.backendSessionId);
      }
      if (running.has(session.id)) agents.add(session.backendSessionId);
    }
  }
  return { terminals: terminals.size, agents: agents.size, elsewhere: elsewhere.size };
}

/**
 * Closes every pane `states` show in `worktree` and answers whether there were any. It closes none
 * and answers false when `lockHolder` is certainly none of them, since the lock would stay. Each
 * pane gets its close even when another one refuses; a pane whose process already ended refuses
 * nothing.
 *
 * The phone's counterpart is `remove_released` in ssh_worktrees.rs. A pane whose owner session is
 * unknown counts as a possible holder here and is closed; there it releases nothing, and a pane of
 * unknown place refuses the whole delete.
 */
export async function endWorktreePanes(
  states: readonly PaneState[],
  worktree: Worktree,
  close: (backendSessionId: string) => Promise<void>,
  lockHolder?: string | null,
): Promise<boolean> {
  const panes = new Map<string, { name: string; ended: boolean }>();
  let canRelease = !lockHolder;
  for (const state of states) {
    for (const session of panesIn(state, worktree)) {
      const id = session.backendSessionId;
      if (lockHolder && mayHold(session, lockHolder)) canRelease = true;
      const known = panes.get(id);
      panes.set(id, {
        name: known?.name ?? paneName(state, session),
        ended: session.lifecycle === "exited" && known?.ended !== false,
      });
    }
  }
  if (!canRelease) return false;
  const refused: { name: string; code: string; message: string }[] = [];
  for (const [id, { name, ended }] of panes) {
    try {
      await close(id);
    } catch (error) {
      const { code, message } = toIpcError(error);
      if (!ended && code !== "SESSION_NOT_FOUND") refused.push({ name, code, message });
    }
  }
  if (refused.length > 0) {
    throw {
      code: refused[0].code,
      message: refused.map(({ name, message }) => `Could not close "${name}": ${message}`).join("\n"),
    };
  }
  return panes.size > 0;
}
