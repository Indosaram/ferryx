import { noteMachineAnswered, noteMachineInUse, noteMachineUnreachable, sshMachineKey, subscribeMachineContact } from "../lib/machineContact";
import type { RegisteredProject } from "../lib/types";
import { getWorkspaceSnapshot, subscribeWorkspaceSnapshots } from "./workspaceSnapshotCache";

/**
 * SSH panes notice first that their machine went away or came back. A machine is lost when a
 * project's connected panes are all reconnecting; panes restored at start say nothing yet.
 */
export function watchSshPaneContact(listProjects: () => readonly RegisteredProject[]): () => void {
  const wasConnected = new Map<string, boolean>();
  const read = () => {
    for (const project of listProjects()) {
      if (project.target?.kind !== "ssh") continue;
      const key = sshMachineKey(project.target.hostId);
      const states = Object.values(getWorkspaceSnapshot(project.workspaceId)?.sessions ?? {})
        .filter((session) => session.backendSessionId && session.lifecycle !== "exited")
        .map((session) => session.remoteConnectionState);
      const before = wasConnected.get(project.workspaceId);
      if (states.includes("connected")) {
        if (before === true) {
          noteMachineInUse(key);
          continue;
        }
        wasConnected.set(project.workspaceId, true);
        noteMachineAnswered(key);
      } else if (before === true && states.includes("reconnecting")) {
        wasConnected.set(project.workspaceId, false);
        noteMachineUnreachable(key);
      }
    }
  };
  read();
  const stopSnapshots = subscribeWorkspaceSnapshots(read);
  // A listing can fail while the panes say nothing new.
  const stopContact = subscribeMachineContact(read);
  return () => { stopSnapshots(); stopContact(); };
}
