import { useEffect, useRef } from "react";

import { isPaneUnsaved } from "../lib/paneContinuity";
import type { PairedDaemonProjectAdapter } from "../lib/pairedDaemonProject";
import { ownerSessionIdOf } from "../lib/pairedPaneRebind";
import { listTerminalSessions } from "../lib/tauri";
import type { PaneContinuity, RegisteredProject, TerminalSession } from "../lib/types";
import type { WorkspaceAction, WorkspaceState } from "./workspaceStore";

/** The owner announces neither a failed save nor the later one, so a pane shown as unsaved is asked about again. */
export const UNSAVED_PANE_CHECK_MS = 10_000;

/** The id the pane's row has in its owner's list; null for a pane without a process. */
function listedId(session: TerminalSession, isPaired: boolean): string | null {
  if (!session.backendSessionId || session.lifecycle === "exited") return null;
  return isPaired ? ownerSessionIdOf(session) : session.backendSessionId;
}

/** Keeps each running pane's "not saved" mark as its owner lists it: read once per new pane, then until saved. */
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
  const running = sessions.flatMap((session) => listedId(session, isPaired) ?? []).sort().join("\n");
  const unsaved = sessions.some((session) => listedId(session, isPaired) !== null && isPaneUnsaved(session.continuity));

  useEffect(() => {
    if (!enabled || !running) return;
    let stopped = false;
    const read = async () => {
      const rows = new Map<string, PaneContinuity | null | undefined>();
      if (!isPaired) {
        for (const row of await listTerminalSessions()) if (row.running !== false) rows.set(row.sessionId, row.continuity);
      } else if (adapter && remoteWorkspaceId) {
        const listed = await adapter.sessions(remoteWorkspaceId);
        for (const row of listed.sessions) if (row.running) rows.set(row.target.sessionId, row.continuity);
      }
      const current = latest.current.getState();
      if (stopped || (current.workspaceId !== undefined && current.workspaceId !== project.workspaceId)) return;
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
    check();
    const timer = unsaved ? setInterval(check, UNSAVED_PANE_CHECK_MS) : null;
    return () => {
      stopped = true;
      if (timer !== null) clearInterval(timer);
    };
  }, [adapter, enabled, isPaired, project.workspaceId, remoteWorkspaceId, running, unsaved]);
}
