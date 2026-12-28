import { ownerSessionIdOf } from "../lib/pairedPaneRebind";
import { createPairedDaemonProjectAdapter } from "../lib/pairedDaemonProject";
import { owningBackendSessionId } from "../lib/pairedSessionOwners";
import { isPairedProxySessionId, isPairedWorkspaceId, isRemoteWorkspaceId } from "../lib/remoteProject";
import type { PaneContinuity, RegisteredProject, TerminalSession, TerminalSessionSummary } from "../lib/types";
import { readyPairedHost } from "./pairedProjectWorktrees";
import { remoteHostStore } from "./remoteHostStore";

type SessionRow = { running?: boolean; continuity?: PaneContinuity | null };

const isHeld = (row: SessionRow): boolean => row.running !== false || row.continuity?.state === "restoring";

/**
 * Asks the machine that runs a workspace's sessions which of them it still holds. The answer tells,
 * per session, whether it must survive its worktree leaving a listing; null when the machine could
 * not say, or said so only in part, and nothing may be concluded.
 */
export async function ownerHeldSessions(
  workspaceId: string,
  project: RegisteredProject | undefined,
  listTerminalSessions: (() => Promise<TerminalSessionSummary[]>) | undefined,
): Promise<((session: TerminalSession) => boolean) | null> {
  if (isPairedWorkspaceId(workspaceId)) {
    const hostId = project?.target?.kind === "pairedDaemon" ? project.target.hostId : null;
    const host = hostId ? readyPairedHost(remoteHostStore.getState(), hostId) : null;
    if (!host || !project?.remoteWorkspaceId) return null;
    const owner = createPairedDaemonProjectAdapter({ hostId: host.hostId, generation: host.generation });
    await owner.capabilities();
    const answer = await owner.sessions(project.remoteWorkspaceId);
    if (answer.completeness !== "complete") return null;
    const rows = new Map(answer.sessions.map((row) => [row.target.sessionId, row] as const));
    return (session) => {
      const ownerId = ownerSessionIdOf(session)
        ?? (session.backendSessionId ? owningBackendSessionId(session.id, session.backendSessionId) : null);
      // A pane whose owner id is not known yet cannot be looked up, so it is not proven gone.
      if (!ownerId || isPairedProxySessionId(ownerId)) return true;
      const row = rows.get(ownerId);
      return row !== undefined && isHeld(row);
    };
  }
  const isSsh = isRemoteWorkspaceId(workspaceId);
  if (!listTerminalSessions) return isSsh ? null : () => false;
  const rows = new Map((await listTerminalSessions()).map((row) => [row.sessionId, row] as const));
  return (session) => {
    const row = rows.get(session.backendSessionId ?? session.id);
    // The list can lack an SSH session (an older target sends none), so a connected pane counts too.
    return row ? isHeld(row) : isSsh && session.remoteConnectionState === "connected";
  };
}
