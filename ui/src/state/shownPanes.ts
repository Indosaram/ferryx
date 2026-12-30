import { isTerminalTab, type TerminalSession, type TerminalTab } from "../lib/types";
import type { WorkspaceState } from "./workspaceStore";

export type ShownPane = { tab: TerminalTab; session: TerminalSession; worktreePath: string };

/**
 * Every terminal pane some layout of this workspace shows, visible or parked.
 *
 * A `sessions` entry alone does not mean a pane shows the session: closing or parking a layout
 * drops the tab while the entry (and its PTY) survives.
 */
export function shownPanes(state: WorkspaceState): ShownPane[] {
  const panes = new Map<string, ShownPane>();
  for (const layout of [state.layout, ...Object.values(state.worktreeLayouts ?? {})]) {
    for (const tab of layout?.tabs ?? []) {
      if (!isTerminalTab(tab)) continue;
      for (const sessionId of [tab.sessionId, ...Object.values(layout.layoutsByTabId?.[tab.id]?.sessionIdsByLeafId ?? {})]) {
        const session = sessionId ? state.sessions[sessionId] : undefined;
        if (!session || panes.has(session.id)) continue;
        panes.set(session.id, { tab, session, worktreePath: session.worktreePath ?? session.cwd ?? "" });
      }
    }
  }
  return [...panes.values()];
}

/** Path comparison key; the store exports it as `canonicalWorktreeKey`. */
export function canonicalPath(path: string | null | undefined): string {
  if (!path) return "";
  if (/^\\\\\?\\/.test(path) || /^[a-zA-Z]:[\\/]/.test(path)) {
    const stripped = path.replace(/^\\\\\?\\UNC\\/i, "\\\\").replace(/^\\\\\?\\/, "");
    return stripped.replace(/\\/g, "/").replace(/\/+$/, "").toLowerCase();
  }
  return path.replace(/\/+$/, "");
}
