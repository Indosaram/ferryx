import { canAskMachine, isMachineOffline, machineLossCount, machineRefusalCount, machineSuccessCount, noteLoginRefusal, noteMachineAnswered, noteMachineFailure, noteMachineInUse, notePaneAnswered, notePaneLoss, sshMachineKey, subscribeMachineContact } from "../lib/machineContact";
import { isPaneEndedByOwner, isRemoteSessionGoneCode } from "../lib/paneContinuity";
import type { RegisteredProject, TerminalSession } from "../lib/types";
import { getWorkspaceSnapshot, subscribeWorkspaceSnapshots } from "./workspaceSnapshotCache";

/** How long panes that still wait after their machine answered have to reconnect before they count as lost again. */
export const STILL_WAITING_MS = 5_000;

/**
 * Whether this pane holds an answer that only its machine can have given. The local daemon also
 * reports panes as disconnected on its own, for example when no connection runs for one
 * (`OWNER_UNAVAILABLE`) or its login was replaced (`PAIRED_HOST_STALE_GENERATION`), so a failure
 * that is not known to come from the machine proves nothing.
 */
function hasMachineSpoken(session: TerminalSession): boolean {
  // The machine's own record. An end that may be taken back is also derived from the local list.
  if (isPaneEndedByOwner(session) && !session.continuity?.mayReturn) return true;
  const failure = session.remoteFailure;
  // An exit is the only end that is told without a failure.
  if (!failure) return session.remoteConnectionState === "expired";
  // `missing` is the local daemon's word that it does not know the pane.
  if (failure.kind === "missing") return false;
  return isRemoteSessionGoneCode(failure.message) || failure.message === "CONTROL_CONFLICT";
}

/**
 * SSH panes notice first that their machine went away or came back. A machine is lost when a pane
 * there drops and none is connected; panes restored at start say nothing yet. The connection of a
 * program that ends breaks before its end is told, so the machine's answer about a lost pane takes
 * the loss back. When no lost pane waits for the machine any more, such as after a closed tab, the
 * machine is asked once with `listWorktrees`.
 */
export function watchSshPaneContact(
  listProjects: () => readonly RegisteredProject[],
  listWorktrees: (workspaceId: string) => Promise<unknown>,
): () => void {
  let stopped = false;
  // All by machine, because projects share one; a pane is named with its project.
  const connected = new Map<string, ReadonlySet<string>>();
  const lost = new Map<string, ReadonlySet<string>>();
  /** Panes lost before the machine's last answer, until they count again. */
  const excused = new Map<string, { panes: ReadonlySet<string>; timer: ReturnType<typeof setTimeout> }>();
  /** The loss each machine was last asked about. */
  const asked = new Map<string, number>();

  const endExcuse = (key: string) => {
    clearTimeout(excused.get(key)?.timer);
    excused.delete(key);
  };
  const excuseLost = (key: string) => {
    const panes = new Set([...(excused.get(key)?.panes ?? []), ...(lost.get(key) ?? [])]);
    endExcuse(key);
    lost.delete(key);
    excused.set(key, { panes, timer: setTimeout(() => { excused.delete(key); read(); }, STILL_WAITING_MS) });
  };
  const ask = (key: string, workspaceId: string) => {
    const loss = machineLossCount(key);
    if (asked.get(key) === loss || !canAskMachine(key)) return;
    asked.set(key, loss);
    const successCount = machineSuccessCount(key);
    const refusalCount = machineRefusalCount(key);
    // What any project of the machine learned since then is newer than this answer.
    const isCurrent = () => !stopped && machineLossCount(key) === loss && machineSuccessCount(key) === successCount;
    listWorktrees(workspaceId).then(() => {
      if (!isCurrent()) return;
      excuseLost(key);
      noteMachineAnswered(key, loss, refusalCount);
    }, (error: unknown) => {
      noteLoginRefusal(key, error);
      if (!isCurrent()) return;
      noteMachineFailure(key, error);
      if (!isMachineOffline(key)) excuseLost(key);
    });
  };
  const read = () => {
    const machines = new Map<string, { firstProject: string; panes: { workspaceId: string; pane: string; session: TerminalSession }[] }>();
    for (const { workspaceId, target } of listProjects()) {
      if (target?.kind !== "ssh") continue;
      const key = sshMachineKey(target.hostId);
      const machine = machines.get(key) ?? { firstProject: workspaceId, panes: [] };
      machine.panes.push(...Object.values(getWorkspaceSnapshot(workspaceId)?.sessions ?? {})
        .map((session) => ({ workspaceId, pane: JSON.stringify([workspaceId, session.id]), session })));
      machines.set(key, machine);
    }
    for (const [key, { firstProject, panes }] of machines) {
      const panesIn = (state: TerminalSession["remoteConnectionState"]) => panes
        .filter(({ session }) => session.backendSessionId && session.lifecycle !== "exited" && session.remoteConnectionState === state)
        .map(({ pane }) => pane);
      const seen = connected.get(key);
      const known = lost.get(key);
      const up = panesIn("connected");
      if (up.length > 0) {
        const isNews = known !== undefined || up.some((pane) => !seen?.has(pane));
        connected.set(key, new Set([...(seen ?? []), ...up]));
        lost.delete(key);
        endExcuse(key);
        if (isNews) notePaneAnswered(key);
        else noteMachineInUse(key);
        continue;
      }
      const waiting = panesIn("reconnecting").filter((pane) => seen?.has(pane));
      const dropped = waiting.filter((pane) => !known?.has(pane) && !excused.get(key)?.panes.has(pane));
      if (dropped.length > 0) {
        lost.set(key, new Set([...(known ?? []), ...dropped]));
        notePaneLoss(key);
        continue;
      }
      if (!known) continue;
      // Something else, such as a listing, has reached the machine since.
      if (!isMachineOffline(key)) excuseLost(key);
      else if (panes.some(({ pane, session }) => known.has(pane) && !waiting.includes(pane) && hasMachineSpoken(session))) {
        excuseLost(key);
        notePaneAnswered(key);
      } else if (!waiting.some((pane) => known.has(pane))) {
        ask(key, panes.find(({ pane }) => known.has(pane))?.workspaceId ?? firstProject);
      }
    }
  };
  read();
  const stopSnapshots = subscribeWorkspaceSnapshots(read);
  // A listing can fail while the panes say nothing new.
  const stopContact = subscribeMachineContact(read);
  return () => {
    stopped = true;
    for (const key of [...excused.keys()]) endExcuse(key);
    stopSnapshots();
    stopContact();
  };
}
