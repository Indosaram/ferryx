import { isPaneEnded, OWNER_ENDED_REASON } from "../lib/paneContinuity";
import { ownerSessionIdOf } from "../lib/pairedPaneRebind";
import { createPairedDaemonProjectAdapter } from "../lib/pairedDaemonProject";
import { owningBackendSessionId } from "../lib/pairedSessionOwners";
import { isPairedProxySessionId, isPairedWorkspaceId, isRemoteWorkspaceId } from "../lib/remoteProject";
import type { PaneContinuity, RegisteredProject, SessionProcessState, TerminalSession, TerminalSessionList } from "../lib/types";
import { REMOTE_SESSION_GONE_REASON } from "../lib/sessionLifecycle";
import { readyPairedHost } from "./pairedProjectWorktrees";
import { remoteHostStore } from "./remoteHostStore";

type SessionRow = { running?: boolean; processState?: SessionProcessState; continuity?: PaneContinuity | null };

const endedByOwner = (continuity: PaneContinuity | null | undefined): boolean =>
  isPaneEnded(continuity) && continuity?.reason === OWNER_ENDED_REASON && !continuity.mayReturn;

/** Without a process, but its owner keeps it for a Retry, which may resume an agent's conversation. */
const isKeptForRetry = (continuity: PaneContinuity | null | undefined): boolean =>
  isPaneEnded(continuity) && !endedByOwner(continuity);

/** Running, or asleep, or one its owner still means to bring back. */
const isHeld = (row: SessionRow): boolean =>
  row.running !== false || row.processState === "hibernated" || row.processState === "suspended" ||
  row.continuity?.state === "restoring" || isKeptForRetry(row.continuity);

/**
 * Whether an SSH session is recorded as ended. This computer's list cannot tell: it calls a session
 * running only while its link is up, and leaves out the ones it cannot reach.
 */
function isSshSessionEnded(session: TerminalSession, row: SessionRow | undefined): boolean {
  if (row && row.running !== false) return false;
  if (endedByOwner(row?.continuity) || endedByOwner(session.continuity)) return true;
  if (session.backendUnavailableReason === REMOTE_SESSION_GONE_REASON) return true;
  // An expired link with any other failure leaves open whether the program still runs.
  const failure = session.remoteFailure?.kind;
  return session.remoteConnectionState === "expired" && (!failure || failure === "expired" || failure === "missing");
}

/** Whether a saved or parked pane carries a record that its session ended; everything else is still open. */
export const isRecordedEnded = (session: TerminalSession, workspaceId: string): boolean =>
  isRemoteWorkspaceId(workspaceId) ? isSshSessionEnded(session, undefined) : endedByOwner(session.continuity);

/**
 * Asks the machine that runs a workspace's sessions which of them it still holds. The answer tells,
 * per session, whether it must survive its worktree leaving a listing; null when the machine could
 * not say, or said so only in part, and nothing may be concluded.
 */
export async function ownerHeldSessions(
  workspaceId: string,
  project: RegisteredProject | undefined,
  listTerminalSessions: (() => Promise<TerminalSessionList>) | undefined,
  /** Told when a pane cannot be looked up in the answer, for a caller that needs the owner to list it. */
  onUnlookable?: () => void,
): Promise<((session: TerminalSession, worktreeDeletedHere: boolean) => boolean) | null> {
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
      if (!ownerId || isPairedProxySessionId(ownerId)) {
        onUnlookable?.();
        return true;
      }
      const row = rows.get(ownerId);
      return row !== undefined && isHeld(row);
    };
  }
  const isSsh = isRemoteWorkspaceId(workspaceId);
  if (!listTerminalSessions) return isSsh ? null : () => false;
  const listed = await listTerminalSessions();
  if (listed.completeness === "partial") return null;
  const rows = new Map(listed.map((row) => [row.sessionId, row] as const));
  return (session, worktreeDeletedHere) => {
    const row = rows.get(session.backendSessionId ?? session.id);
    if (isSsh) {
      // An unreachable SSH session is left out of the list.
      if (!row) onUnlookable?.();
      return !isSshSessionEnded(session, row);
    }
    // Nothing brings back a failed or interrupted pane whose worktree the user deleted.
    if (worktreeDeletedHere && row?.running === false && isKeptForRetry(row.continuity)) return false;
    return row !== undefined && isHeld(row);
  };
}
