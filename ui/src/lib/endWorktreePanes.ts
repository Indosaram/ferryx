import { staticTabLabel } from "./tabTitle";
import { toIpcError } from "./tauri";
import { isTerminalTab, type LayoutState, type TerminalSession, type Worktree } from "./types";

type PaneState = { sessions: Record<string, TerminalSession>; layout: LayoutState };

function paneName({ layout }: PaneState, session: TerminalSession): string {
  const tab = layout.tabs.filter(isTerminalTab).find((candidate) => candidate.sessionId === session.id
    || Object.values(layout.layoutsByTabId[candidate.id]?.sessionIdsByLeafId ?? {}).includes(session.id));
  return tab ? staticTabLabel(tab) : session.backendSessionId ?? session.id;
}

/**
 * Closes every pane `states` show in `worktree` and answers whether there were any. Each pane gets
 * its close even when another one refuses; a pane whose process already ended refuses nothing.
 */
export async function endWorktreePanes(
  states: readonly PaneState[],
  worktree: Worktree,
  close: (backendSessionId: string) => Promise<void>,
): Promise<boolean> {
  const panes = new Map<string, { name: string; ended: boolean }>();
  for (const state of states) {
    for (const session of Object.values(state.sessions)) {
      const id = session.backendSessionId;
      if (!id || session.workspaceId !== worktree.workspaceId
        || (session.worktreePath ?? session.cwd) !== worktree.path) continue;
      const known = panes.get(id);
      panes.set(id, {
        name: known?.name ?? paneName(state, session),
        ended: session.lifecycle === "exited" && known?.ended !== false,
      });
    }
  }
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
