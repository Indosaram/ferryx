import { isLoginRefused, isMachineUnreachable } from "./recoveryReasonCopy";
import { toIpcError } from "./tauri";

/**
 * What this window knows about reaching the machines of its projects, by key: an SSH host's
 * (`sshMachineKey`), or the workspace id of a paired project.
 *
 * A paired machine also announces itself (`pairedHostReachability`); nothing announces an SSH
 * machine, so its last answer, or the loss of it, is recorded here.
 */
/** Asked machines without an answer, with the machine's own key where the asked key is one of its projects. */
const awaited = new Map<string, string>();
const answered = new Set<string>();
const unreachable = new Set<string>();
/** Machines that refused the last login of a request: every further one can lock the person out. */
const loginRefused = new Set<string>();
/** How often a machine refused a login. */
const refusals = new Map<string, number>();
/** How often a machine did what it was asked; a refusal does not count. */
const successes = new Map<string, number>();
/** How often the panes of a machine lost it. */
const paneLosses = new Map<string, number>();
const listeners = new Set<() => void>();
const returnListeners = new Set<(key: string) => void>();

function notify(): void {
  for (const listener of [...listeners]) listener();
}

export const sshMachineKey = (hostId: string): string => `ssh-host:${hostId}`;

/** Every project of a paired machine waits for this one; any reply of its daemon answers it. */
export const pairedMachineKey = (hostId: string): string => `paired-host:${hostId}`;

/** A project of this machine is being opened. Counts only until the machine's first answer in this run. */
export function noteMachineAsked(key: string, machineKey = key): void {
  if (answered.has(key) || answered.has(machineKey) || awaited.has(key)) return;
  awaited.set(key, machineKey);
  notify();
}

/**
 * Records that a request to the machine succeeded. One sent before the panes lost the machine
 * (`lossCount`: `machineLossCount` when it was sent) does not prove that it is still there, and
 * one sent before a refused login (`refusalCount`: `machineRefusalCount` then) does not lift it.
 */
export function noteMachineAnswered(
  key: string, lossCount = machineLossCount(key), refusalCount = machineRefusalCount(key),
): void {
  if (refusalCount === machineRefusalCount(key)) loginRefused.delete(key);
  if (lossCount === machineLossCount(key)) notePaneAnswered(key);
}

/** A pane answered over a connection that may be older than a refused login, so it lifts no refusal. */
export function notePaneAnswered(key: string): void {
  successes.set(key, machineSuccessCount(key) + 1);
  noteMachineHeard(key);
}

/** Changes whenever a request to the machine succeeds, so a caller can tell whether one did since it last looked. */
export const machineSuccessCount = (key: string): number => successes.get(key) ?? 0;

/** Changes whenever the panes of a machine lose it, so a late answer can be told from a new one. */
export const machineLossCount = (key: string): number => paneLosses.get(key) ?? 0;

/** Changes whenever a machine refuses a login, so a success sent before that can be told from a new one. */
export const machineRefusalCount = (key: string): number => refusals.get(key) ?? 0;

function noteMachineHeard(key: string): void {
  answered.add(key);
  let isWaitOver = false;
  for (const [askedKey, machineKey] of awaited) {
    if (askedKey === key || machineKey === key) isWaitOver = awaited.delete(askedKey);
  }
  const isBack = unreachable.delete(key);
  if (isWaitOver || isBack) notify();
  if (isBack) for (const listener of [...returnListeners]) listener(key);
}

/** A connected pane proves that the machine is there, so a request that ran out of time was only slow. */
export function noteMachineInUse(key: string): void {
  if (unreachable.delete(key)) notify();
}

export function noteMachineUnreachable(key: string): void {
  if (unreachable.has(key)) return;
  unreachable.add(key);
  notify();
}

/** The panes of a machine lost it; answers to requests sent before no longer count. */
export function notePaneLoss(key: string): void {
  paneLosses.set(key, machineLossCount(key) + 1);
  noteMachineUnreachable(key);
}

/** Remembers a refused login, however late its answer is. */
export function noteLoginRefusal(key: string, error: unknown): void {
  if (!isLoginRefused(toIpcError(error))) return;
  loginRefused.add(key);
  refusals.set(key, machineRefusalCount(key) + 1);
}

/** Records how a request to the machine failed: a refusal is an answer too, unless it is a late one. */
export function noteMachineFailure(key: string, error: unknown, lossCount = machineLossCount(key)): void {
  noteLoginRefusal(key, error);
  if (isMachineUnreachable(toIpcError(error))) noteMachineUnreachable(key);
  else if (lossCount === machineLossCount(key)) noteMachineHeard(key);
}

/** Whether Ferryx may log in to the machine by itself, as far as this window's own requests tell. */
export const canAskMachine = (key: string): boolean => !loginRefused.has(key);

/** Whether the machine was asked and has not answered once since this window started. */
export const isMachineAwaited = (key: string): boolean => awaited.has(key);

export const isMachineOffline = (key: string): boolean => unreachable.has(key);

export function subscribeMachineContact(listener: () => void): () => void {
  listeners.add(listener);
  return () => { listeners.delete(listener); };
}

/** Calls `listener` when a machine that could not be reached answers again. */
export function onMachineReturned(listener: (key: string) => void): () => void {
  returnListeners.add(listener);
  return () => { returnListeners.delete(listener); };
}

export function resetMachineContactForTests(): void {
  awaited.clear();
  answered.clear();
  unreachable.clear();
  loginRefused.clear();
  refusals.clear();
  successes.clear();
  paneLosses.clear();
  notify();
}
