import { noteMachineAnswered, noteMachineFailure, noteMachineInUse, noteMachineUnreachable, sshMachineKey, subscribeMachineContact } from "../lib/machineContact";
import { isPaneEnded, isPaneEndedByOwner } from "../lib/paneContinuity";
import type { RegisteredProject, TerminalSession } from "../lib/types";
import { getWorkspaceSnapshot, subscribeWorkspaceSnapshots } from "./workspaceSnapshotCache";

/** Failures of the way to a machine, or of the local daemon that no longer knows the pane. */
const NOT_FROM_MACHINE: readonly NonNullable<TerminalSession["remoteFailure"]>["kind"][] = ["network", "transport", "missing"];

/**
 * Whether the machine itself said what became of a pane that had lost its connection: its program
 * is over, it could not be restored, or the machine refuses it. Any of these is an answer.
 */
function hasMachineSpoken(session: TerminalSession): boolean {
  // A running pane that was restored keeps the notice of its earlier interruption.
  if (isPaneEndedByOwner(session) || (session.lifecycle === "exited" && isPaneEnded(session.continuity))) return true;
  if (session.remoteFailure && NOT_FROM_MACHINE.includes(session.remoteFailure.kind)) return false;
  return session.remoteConnectionState === "expired" || session.remoteFailure?.kind === "expired" ||
    (session.remoteConnectionState === "disconnected" && session.remoteFailure != null);
}

/**
 * SSH panes notice first that their machine went away or came back. A machine is lost when a
 * project's connected panes are all reconnecting; panes restored at start say nothing yet. The
 * connection of a program that ends breaks before its end is told, so any answer about a lost pane
 * takes the loss back. When the lost panes leave without one, such as a closed tab, nothing is left
 * to tell whether the machine is there, so it is asked with `listWorktrees`.
 */
export function watchSshPaneContact(
  listProjects: () => readonly RegisteredProject[],
  listWorktrees: (workspaceId: string) => Promise<unknown>,
): () => void {
  let stopped = false;
  const connected = new Map<string, ReadonlySet<string>>();
  const lost = new Map<string, ReadonlySet<string>>();
  const ask = (workspaceId: string, key: string) => {
    // A pane lost since then tells more than an answer to the older question.
    const settle = (note: () => void) => { if (!stopped && !lost.has(workspaceId)) note(); };
    listWorktrees(workspaceId).then(
      () => settle(() => noteMachineAnswered(key)),
      (error: unknown) => settle(() => noteMachineFailure(key, error)),
    );
  };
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
        continue;
      }
      if (!known) continue;
      const hasAnswer = sessions.some((session) => known.has(session.id) && !down.includes(session.id) && hasMachineSpoken(session));
      if (!hasAnswer && down.length > 0) continue;
      // Panes that still wait stay known, so only another loss counts from here.
      if (down.length > 0) lost.set(project.workspaceId, new Set(down));
      else lost.delete(project.workspaceId);
      if (hasAnswer) noteMachineAnswered(key);
      else ask(project.workspaceId, key);
    }
  };
  read();
  const stopSnapshots = subscribeWorkspaceSnapshots(read);
  // A listing can fail while the panes say nothing new.
  const stopContact = subscribeMachineContact(read);
  return () => { stopped = true; stopSnapshots(); stopContact(); };
}
