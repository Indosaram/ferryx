import { owningBackendSessionId } from '../../lib/pairedSessionOwners';
import { backendSessionIdOf } from '../../lib/supervisorPanel/sessionAttention';
import type { WorkspaceState } from '../../state/workspaceStore';

/** The daemon session id a `local:<backendSessionId>` ref names on this computer, else null. */
export function localBackendSessionId(sessionRef: string): string | null {
  const prefix = 'local:';
  if (!sessionRef.startsWith(prefix)) return null;
  return sessionRef.slice(prefix.length) || null;
}

/**
 * Finds the open pane whose daemon session is the `<hostId>:<backendSessionId>` ref: the one that
 * runs it, else the one it ended in.
 */
export function findSessionByBackendId(
  sessionRef: string,
  states: Iterable<readonly [string, WorkspaceState]>,
): { workspaceId: string; sessionId: string } | null {
  const backendId = backendSessionIdOf(sessionRef);
  if (!backendId) return null;
  let ended: { workspaceId: string; sessionId: string } | null = null;
  for (const [workspaceId, state] of states) {
    for (const session of Object.values(state.sessions)) {
      const id = session.backendSessionId ?? session.lastBackendSessionId;
      if (!id || (id !== backendId && owningBackendSessionId(session.id, id) !== backendId)) continue;
      const place = { workspaceId, sessionId: session.id };
      if (session.backendSessionId) return place;
      ended ??= place;
    }
  }
  return ended;
}
