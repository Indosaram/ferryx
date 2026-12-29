import { noteMachineAnswered, noteMachineInUse, noteMachineUnreachable, sshMachineKey, subscribeMachineContact } from "../lib/machineContact";
import { isPaneEnded, isPaneEndedByOwner } from "../lib/paneContinuity";
import type { RegisteredProject, TerminalSession } from "../lib/types";
import { getWorkspaceSnapshot, subscribeWorkspaceSnapshots } from "./workspaceSnapshotCache";

/** Whether the machine itself said that this pane's program is over, so it did answer. */
function isEndTold(session: TerminalSession): boolean {
  return session.lifecycle === "exited" && (isPaneEndedByOwner(session) || isPaneEnded(session.continuity) ||
    session.remoteFailure?.kind === "expired" ||
    (session.remoteConnectionState === "expired" && !session.backendSessionId));
}

/**
 * SSH panes notice first that their machine went away or came back. A machine is lost when a
 * project's connected panes are all reconnecting; panes restored at start say nothing yet. The
 * connection of a program that ends breaks before its end is told, so that end takes the loss back.
 */
export function watchSshPaneContact(listProjects: () => readonly RegisteredProject[]): () => void {
  const connected = new Map<string, ReadonlySet<string>>();
  const lost = new Map<string, ReadonlySet<string>>();
  const read = () => {
    for (const project of listProjects()) {
      if (project.target?.kind !== "ssh") continue;
      const key = sshMachineKey(project.target.hostId);
      const sessions = Object.values(getWorkspaceSnapshot(project.workspaceId)?.sessions ?? {});
      const idsIn = (state: TerminalSession["remoteConnectionState"]) => sessions
        .filter((session) => session.backendSessionId && session.lifecycle !== "exited" && session.remoteConnectionState === state)
        .map((session) => session.id);
      const seen = connected.get(project.workspaceId);
      const known = lost.get(project.workspaceId);
      const up = idsIn("connected");
      if (up.length > 0) {
        connected.set(project.workspaceId, new Set([...(seen ?? []), ...up]));
        lost.delete(project.workspaceId);
        if (seen && !known) noteMachineInUse(key);
        else noteMachineAnswered(key);
        continue;
      }
      const down = idsIn("reconnecting").filter((id) => seen?.has(id));
      if (down.some((id) => !known?.has(id))) {
        lost.set(project.workspaceId, new Set([...(known ?? []), ...down]));
        noteMachineUnreachable(key);
      } else if (down.length === 0 && sessions.some((session) => known?.has(session.id) && isEndTold(session))) {
        lost.delete(project.workspaceId);
        noteMachineAnswered(key);
      }
    }
  };
  read();
  const stopSnapshots = subscribeWorkspaceSnapshots(read);
  // A listing can fail while the panes say nothing new.
  const stopContact = subscribeMachineContact(read);
  return () => { stopSnapshots(); stopContact(); };
}
