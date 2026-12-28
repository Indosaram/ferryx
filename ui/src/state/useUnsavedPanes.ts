import { useEffect, useRef } from "react";

import { isPaneUnsaved } from "../lib/paneContinuity";
import type { PairedDaemonProjectAdapter } from "../lib/pairedDaemonProject";
import { ownerSessionIdOf } from "../lib/pairedPaneRebind";
import { isRemoteWorkspaceId } from "../lib/remoteProject";
import { listTerminalSessions, onLocalPanesChanged, onPairedHostPanesChanged } from "../lib/tauri";
import type { PaneContinuity, RegisteredProject, TerminalSession } from "../lib/types";
import type { WorkspaceAction, WorkspaceState } from "./workspaceStore";

/** The id the pane's row has in its owner's list; null for a pane without a process. */
function listedId(session: TerminalSession, isPaired: boolean): string | null {
  if (!session.backendSessionId || session.lifecycle === "exited") return null;
  return isPaired ? ownerSessionIdOf(session) : session.backendSessionId;
}

/** The owner may have saved or failed to save a pane while the connection to it was gone. */
function isCutOff(session: TerminalSession): boolean {
  return session.remoteConnectionState === "reconnecting" || session.remoteConnectionState === "disconnected";
}

/**
 * Keeps each running pane's "not saved" mark as its owner lists it: read for a new or reconnected
 * pane, and when the owner announces a pane change. The store itself follows that announcement for
 * local panes (`followLocalPanes`).
 */
export function useUnsavedPanes({ project, state, getState, dispatch, enabled, adapter }: {
  project: RegisteredProject;
  state: WorkspaceState;
  getState: () => WorkspaceState;
  dispatch: (action: WorkspaceAction) => void;
  enabled: boolean;
  adapter: PairedDaemonProjectAdapter | null;
}): void {
  const isPaired = project.target?.kind === "pairedDaemon";
  const remoteWorkspaceId = project.remoteWorkspaceId;
  const latest = useRef({ getState, dispatch });
  latest.current = { getState, dispatch };
  const sessions = Object.values(state.sessions);
  const running = sessions.flatMap((session) => (isCutOff(session) ? null : listedId(session, isPaired)) ?? []).sort().join("\n");
  const hostId = project.target?.kind === "pairedDaemon" ? project.target.hostId : null;

  useEffect(() => {
    if (!enabled || !running) return;
    let stopped = false;
    let reads = 0;
    let unsubscribe: (() => void) | null = null;
    const read = async () => {
      const turn = ++reads;
      const rows = new Map<string, PaneContinuity | null | undefined>();
      if (!isPaired) {
        for (const row of await listTerminalSessions()) if (row.running !== false) rows.set(row.sessionId, row.continuity);
      } else if (adapter && remoteWorkspaceId) {
        const listed = await adapter.sessions(remoteWorkspaceId);
        for (const row of listed.sessions) if (row.running) rows.set(row.target.sessionId, row.continuity);
      }
      const current = latest.current.getState();
      // An older answer must not undo what a later read found.
      if (stopped || turn !== reads || (current.workspaceId !== undefined && current.workspaceId !== project.workspaceId)) return;
      for (const session of Object.values(current.sessions)) {
        const id = listedId(session, isPaired);
        if (!id || !rows.has(id)) continue;
        const continuity = rows.get(id) ?? null;
        if (isPaneUnsaved(continuity) === isPaneUnsaved(session.continuity)) continue;
        latest.current.dispatch({
          type: "PANE_CONTINUITY", sessionId: session.id, backendSessionId: session.backendSessionId, continuity, reconnecting: false,
        });
      }
    };
    const check = () => void read().catch((error: unknown) => console.warn("Could not read which panes are saved", error));
    const listen = async () => {
      if (isPaired) return onPairedHostPanesChanged((changed) => { if (changed === hostId) check(); });
      return isRemoteWorkspaceId(project.workspaceId) ? onLocalPanesChanged(check) : null;
    };
    // Read only once listening, so no change falls between the two.
    void listen()
      .then((unlisten) => {
        if (stopped) unlisten?.();
        else unsubscribe = unlisten;
      })
      .catch((error: unknown) => console.warn("Pane changes are not observed", error))
      .then(() => { if (!stopped) check(); });
    return () => {
      stopped = true;
      unsubscribe?.();
    };
  }, [adapter, enabled, hostId, isPaired, project.workspaceId, remoteWorkspaceId, running]);
}
