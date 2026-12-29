/**
 * Follows a paired pane to the session its owning daemon restored it as. Several watchers can see
 * one loss, so they all come through here and share one answer. Nothing is ever spawned.
 */
import { remoteHostStore } from "../state/remoteHostStore";
import type { LocalRecoveryAdmissionResult, WorkspaceAction, WorkspaceState } from "../state/workspaceStore";
import { getInPlaceRestartStartup } from "./agentResumeAffordance";
import {
  findReplacementRow,
  isPaneEnded,
  isPaneUnrecorded,
  isRemoteSessionGoneCode,
  OWNER_ENDED_REASON,
  recordedEnd,
  paneContinuitySupport,
} from "./paneContinuity";
import { createPairedDaemonProjectAdapter, type PairedDaemonProjectAdapter } from "./pairedDaemonProject";
import { isPairedProxySessionId, isPairedWorkspaceId, resolvePairedStartup } from "./remoteProject";
import { coalesceListCalls } from "./sshRecovery";
import { describeTerminal, pairedTerminalReattach, replacementSessionId, toIpcError } from "./tauri";
import type { PaneContinuity, TerminalSession } from "./types";

export type PairedOwnerAdapter = Pick<PairedDaemonProjectAdapter, "context" | "capabilities" | "sessions" | "session">;

type OwnerSessionList = Awaited<ReturnType<PairedDaemonProjectAdapter["sessions"]>>;
type OwnerSessionRow = OwnerSessionList["sessions"][number];

export type PairedPaneContext = {
  getState: (workspaceId: string) => WorkspaceState | null;
  dispatch: (workspaceId: string, action: WorkspaceAction) => void;
  ownerFor?: (hostId: string) => PairedOwnerAdapter | null;
};

export type PairedPaneProject = {
  workspaceId: string;
  target?: { kind: string; hostId?: string } | null;
  remoteWorkspaceId?: string;
};

export type PairedPaneBinding = {
  sessionId: string;
  /** The binding the loss was observed on; the pane is left alone once it moved on. */
  backendSessionId: string | null;
  /** The owner's id of the lost session, when the report carried it. */
  ownerSessionId?: string | null;
  daemonEpoch?: string | null;
};

/** `lost` is today's outcome; every other one keeps the pane as not lost. */
export type LostPaneOutcome = "lost" | "rebound" | "waiting";

const LAYOUT_SYNC_PREFIX = "layout-sync:";

/** The owner's session id a pane shows, when this window knows it. */
export function ownerSessionIdOf(
  session: { id: string; ownerSessionId?: string | null } | undefined,
): string | null {
  if (!session) return null;
  if (session.ownerSessionId) return session.ownerSessionId;
  return session.id.startsWith(LAYOUT_SYNC_PREFIX) ? session.id.slice(LAYOUT_SYNC_PREFIX.length) : null;
}

/** The pane is still bound to the owner's session id, which this computer's daemon cannot attach. */
export function isUnadoptedPane(session: TerminalSession): boolean {
  return !!session.backendSessionId && isPairedWorkspaceId(session.workspaceId) &&
    ownerSessionIdOf(session) === session.backendSessionId;
}

function pairedOwner(hostId: string): PairedDaemonProjectAdapter | null {
  const state = remoteHostStore.getState();
  const host = state.hosts[hostId];
  if (state.nativeStatus !== "ready" || !host?.generation || host.authStatus !== "paired" || host.grantScope !== "machine") {
    return null;
  }
  return createPairedDaemonProjectAdapter({ hostId, generation: host.generation });
}

/** A host this computer no longer knows, or holds no machine grant on, cannot restore a pane. */
function hostCannotRestore(hostId: string): boolean {
  const state = remoteHostStore.getState();
  const host = state.hosts[hostId];
  return state.nativeStatus === "ready" && (!host || (host.grantScope !== undefined && host.grantScope !== "machine"));
}

/**
 * Binds the existing frontend session to the owner's session in `row`. The pane stays mounted and
 * its output sequence starts over; a pane that moved on meanwhile is left alone.
 */
export async function followOwnerSession(
  context: PairedPaneContext,
  owner: Pick<PairedOwnerAdapter, "context">,
  workspaceId: string,
  pane: PairedPaneBinding,
  row: OwnerSessionRow,
): Promise<boolean> {
  const backendSessionId = await pairedTerminalReattach({ ...owner.context, target: row.target });
  const details = await describeTerminal(backendSessionId).catch(() => null);
  const current = context.getState(workspaceId)?.sessions[pane.sessionId];
  if (!current || current.backendSessionId !== pane.backendSessionId) return false;
  // A pane reopened as a plain shell no longer runs its agent.
  const plainShell = row.continuity?.state === "interrupted" || row.continuity?.state === "failed";
  const providerSession = row.providerSession ?? row.launchProviderSession;
  context.dispatch(workspaceId, {
    type: "REBIND_SESSION_BACKEND",
    sessionId: pane.sessionId,
    backendSessionId,
    cwd: row.cwd,
    daemonEpoch: row.target.daemonEpoch,
    incarnation: details?.incarnation ?? null,
    clearAgent: plainShell,
    ownerSessionId: row.target.sessionId,
    continuity: row.continuity ?? null,
    ...(!plainShell && row.agentType ? { agentType: row.agentType } : {}),
    ...(!plainShell && providerSession ? { providerSession } : {}),
  });
  return true;
}

/**
 * What the owner says about a pane its session list does not show. `crashed` is an exit after which
 * the owner may still offer the pane again, or an older owner cannot say: only a person closes its tab.
 */
export async function ownerPaneState(
  owner: Pick<PairedOwnerAdapter, "session">,
  lostSessionId: string,
  daemonEpoch: string | null | undefined,
): Promise<{ replacement: string } | "present" | "exited" | "crashed" | "closed" | "gone"> {
  try {
    // `running` also covers a pane the owner keeps without a process, such as one being restored.
    const answer = await owner.session(lostSessionId, daemonEpoch ?? "0"); // "0": the owner's current epoch
    if (answer.status === "exited") {
      const mayReturn = answer.session?.continuity?.mayReturn ?? (answer.exit?.code !== 0);
      return mayReturn ? "crashed" : "exited";
    }
    return answer.status === "expired" ? "gone" : "present";
  } catch (error) {
    const replacement = replacementSessionId(error);
    if (replacement) return { replacement };
    const ended = recordedEnd(toIpcError(error).details);
    if (ended) return ended;
    if (isRemoteSessionGoneCode(toIpcError(error).code)) return "gone";
    throw error;
  }
}

const retries = new Map<string, Promise<void>>();

/**
 * The user's Retry of a paired pane, sent to the machine that owns it; repeated presses share one
 * request. Null when this window cannot ask: no paired host, or one without pane continuity.
 */
export function pairedPaneRetry(
  session: TerminalSession,
  ownerFor: (hostId: string) => Pick<PairedDaemonProjectAdapter, "restorePane"> | null = pairedOwner,
): (() => Promise<void>) | null {
  const startup = resolvePairedStartup(session.workspaceId);
  const hostId = startup?.kind === "pairedDaemon" ? startup.hostId : null;
  const ownerSessionId = ownerSessionIdOf(session);
  if (!hostId || !ownerSessionId || paneContinuitySupport(hostId) !== true) return null;
  return () => {
    const key = `${hostId}\u0000${ownerSessionId}`;
    let retry = retries.get(key);
    if (!retry) {
      retry = (async () => {
        const owner = ownerFor(hostId);
        if (!owner) throw new Error("The computer that owns this pane is not connected.");
        await owner.restorePane(ownerSessionId);
      })().finally(() => retries.delete(key));
      retries.set(key, retry);
    }
    return retry;
  };
}

/** A pane whose owner is still bringing it back, has not given it a process here yet, or gave up. */
export function isAwaitingOwner(session: TerminalSession): boolean {
  if (session.lifecycle !== "exited" && isUnadoptedPane(session)) return true;
  // Set waiting without a reason: the owner's next pane change can answer as well as a reconnect.
  if (!session.continuity) {
    return session.remoteConnectionState === "reconnecting" && !!ownerSessionIdOf(session) &&
      isPairedProxySessionId(session.backendSessionId);
  }
  // An end can be corrected by a later list that names the pane.
  if (session.continuity.reason === OWNER_ENDED_REASON) return true;
  // Retry may be pressed on any machine, so an ended pane keeps listening.
  if (session.lifecycle === "exited") return isPaneEnded(session.continuity);
  return session.continuity.state === "restoring" || !isPairedProxySessionId(session.backendSessionId);
}

/**
 * Hands an agent pane its owner has no record of to the auto-resume, like a local one. The owner
 * admits one resume of a conversation and answers any other with the session that runs it, so
 * several desktops may ask. A resume the owner would refuse is not tried: the pane keeps its notice.
 */
function resumeUnrecordedPane(
  context: PairedPaneContext,
  workspaceId: string,
  pane: PairedPaneBinding & { backendSessionId: string },
  row: OwnerSessionRow,
): boolean {
  const { sessionId, backendSessionId } = pane;
  const session = context.getState(workspaceId)?.sessions[sessionId];
  if (!session || session.backendSessionId !== backendSessionId || !isPaneUnrecorded(row.continuity) ||
      session.continuity?.reason === OWNER_ENDED_REASON) return false;
  const startup = getInPlaceRestartStartup(session);
  if (!startup || startup.providerSession.transcriptPath) return false;
  // An end shown earlier would keep the pane from being lost.
  context.dispatch(workspaceId, { type: "PANE_CONTINUITY", sessionId, backendSessionId,
    continuity: null, ownerSessionId: row.target.sessionId, reconnecting: false });
  context.dispatch(workspaceId, { type: "REMOTE_SESSION_GONE", sessionId, backendSessionId });
  return true;
}

/** Attaches the pane once its process runs, or ends it with the owner's reason when the restore gave up. */
async function readRestoringPane(
  context: PairedPaneContext,
  owner: PairedOwnerAdapter,
  project: PairedPaneProject,
  pane: PairedPaneBinding & { backendSessionId: string },
  { sessions: rows, completeness }: OwnerSessionList,
): Promise<void> {
  const { workspaceId } = project;
  const { sessionId, backendSessionId } = pane;
  const bound = context.getState(workspaceId)?.sessions[sessionId];
  const ownerId = ownerSessionIdOf(bound);
  if (!project.remoteWorkspaceId || !ownerId || bound?.backendSessionId !== backendSessionId) return;
  const ownerEnded = bound.continuity?.reason === OWNER_ENDED_REASON;
  if (ownerEnded && completeness !== "complete") return;
  const row = findReplacementRow(rows, ownerId) ?? rows.find((candidate) => candidate.target.sessionId === ownerId);
  if (!row) {
    if (!ownerEnded || bound.lifecycle !== "exited") {
      await settleLostPairedPane({ ...context, ownerFor: () => owner }, project, pane);
    }
  } else {
    await showOwnerRow(context, owner, workspaceId, pane, row);
  }
}

/** Shows what the owner's row says: its running session, a restore under way, or why it ended. */
async function showOwnerRow(
  context: PairedPaneContext,
  owner: PairedOwnerAdapter,
  workspaceId: string,
  pane: PairedPaneBinding & { backendSessionId: string },
  row: OwnerSessionRow,
): Promise<void> {
  const { sessionId, backendSessionId } = pane;
  if (row.running) {
    await followOwnerSession(context, owner, workspaceId, pane, row);
  } else if (row.continuity) {
    if (resumeUnrecordedPane(context, workspaceId, pane, row)) return;
    const ended = isPaneEnded(row.continuity);
    const shown = context.getState(workspaceId)?.sessions[sessionId];
    if (ended && shown?.lifecycle === "exited" && shown.continuity?.state === row.continuity.state &&
        shown.continuity.reason === row.continuity.reason) return;
    context.dispatch(workspaceId, { type: "PANE_CONTINUITY", sessionId, backendSessionId,
      continuity: row.continuity, ownerSessionId: row.target.sessionId, reconnecting: !ended, ended });
  }
}

/** Another device controls the pane, so this window is not attached and hears nothing about it. */
export function isHeldElsewhere(session: TerminalSession): boolean {
  return !!session.backendSessionId && session.lifecycle !== "exited" &&
    session.recoveryState?.phase === "blocked" && session.recoveryState.reason === "CONTROL_CONFLICT";
}

const ownerReads = new Map<string, { again: boolean; done: Promise<void> }>();

/**
 * Reads the owner's rows once for every pane of `hostId` that hears nothing by itself: one awaiting
 * its owner, and one another device controls. A change announced while a read is in flight causes
 * one more read.
 */
export function followUnattachedPanes(
  context: PairedPaneContext,
  hostId: string,
  listProjects: () => readonly PairedPaneProject[],
): Promise<void> {
  const running = ownerReads.get(hostId);
  if (running) {
    running.again = true;
    return running.done;
  }
  const read = { again: false, done: Promise.resolve() };
  ownerReads.set(hostId, read);
  read.done = (async () => {
    do {
      read.again = false;
      await readUnattachedPanes(context, hostId, listProjects());
    } while (read.again);
  })().finally(() => ownerReads.delete(hostId));
  return read.done;
}

/** The user's Retry of a pane without a proxy: asks its owner again. Returns how to stop listening. */
export function retryUnadoptedPane(
  context: PairedPaneContext,
  hostId: string,
  listProjects: () => readonly PairedPaneProject[],
  session: TerminalSession,
  onResult: (result: LocalRecoveryAdmissionResult) => void,
): () => void {
  let waiting = true;
  onResult({ kind: "pending" });
  void followUnattachedPanes(context, hostId, listProjects)
    .catch((error: unknown) => console.warn("Could not adopt a paired pane:", error))
    .then(() => {
      if (!waiting) return;
      const latest = context.getState(session.workspaceId)?.sessions[session.id];
      onResult({ kind: !latest || latest.lifecycle === "exited" ? "exited"
        : latest.backendSessionId === session.backendSessionId ? "cancelled" : "rebound" });
    });
  return () => { waiting = false; };
}

async function readUnattachedPanes(
  context: PairedPaneContext,
  hostId: string,
  projects: readonly PairedPaneProject[],
): Promise<void> {
  const panes = projects
    .filter((project) => project.target?.kind === "pairedDaemon" && project.target.hostId === hostId)
    .flatMap((project) => Object.values(context.getState(project.workspaceId)?.sessions ?? {})
      .filter((session) => session.backendSessionId && (isHeldElsewhere(session) || isAwaitingOwner(session)))
      .map((session) => ({ project, held: isHeldElsewhere(session),
        pane: { sessionId: session.id, backendSessionId: session.backendSessionId! } })));
  if (panes.length === 0) return;
  const owner = (context.ownerFor ?? pairedOwner)(hostId);
  if (!owner) return;
  const list = await owner.sessions();
  // A pane the list does not name asks again before it is lost; those lists are shared as well.
  const shared = { ...owner, sessions: coalesceListCalls(() => owner.sessions()) };
  await Promise.all([
    readHeldPanes(context, owner, panes.filter(({ held }) => held), list.sessions),
    ...panes.filter(({ held }) => !held).map(({ project, pane }) =>
      readRestoringPane(context, shared, project, pane, list)
        .catch((error: unknown) => console.warn("Restoring paired pane is not readable yet:", error))),
  ]);
}

const isPlainShell = (session: TerminalSession): boolean => !session.agentType && !session.providerSession;

/**
 * Ends a pane by its owner's record of the end. The tab of a plain shell that was closed, or that
 * ended for good, goes with it; an agent's conversation can still be continued from its tab, and a
 * crashed shell keeps its tab until a person closes it.
 */
function endRecordedPane(
  context: PairedPaneContext,
  workspaceId: string,
  { sessionId, backendSessionId }: PairedPaneBinding & { backendSessionId: string },
  end: "exited" | "crashed" | "closed",
): void {
  const session = context.getState(workspaceId)?.sessions[sessionId];
  context.dispatch(workspaceId, end !== "crashed" && session && isPlainShell(session)
    ? { type: "SESSION_CLOSED", sessionId, backendSessionId }
    : { type: "REMOTE_SESSION_GONE", sessionId, backendSessionId, endRecorded: true });
}

/**
 * A pane that ended on its owner is shown as ended and a replaced one follows its replacement. One
 * still running keeps waiting for "Use here", held or not: the rows do not say who controls it.
 */
async function readHeldPanes(
  context: PairedPaneContext,
  owner: PairedOwnerAdapter,
  held: readonly { project: PairedPaneProject; pane: PairedPaneBinding & { backendSessionId: string } }[],
  rows: readonly OwnerSessionRow[],
): Promise<void> {
  for (const { project: { workspaceId }, pane } of held) {
    // Read again before every change: the user may have pressed "Use here" meanwhile.
    const current = () => {
      const session = context.getState(workspaceId)?.sessions[pane.sessionId];
      return session?.backendSessionId === pane.backendSessionId && isHeldElsewhere(session) ? session : undefined;
    };
    const ownerId = ownerSessionIdOf(current());
    if (!ownerId) continue;
    try {
      let row = findReplacementRow(rows, ownerId) ?? rows.find((candidate) => candidate.target.sessionId === ownerId);
      if (row?.running && row.target.sessionId === ownerId) continue;
      if (!row || (!row.running && row.continuity?.state !== "restoring" && !isPaneEnded(row.continuity))) {
        const state = await ownerPaneState(owner, ownerId, current()?.daemonEpoch);
        if (!current()) continue;
        if (state === "exited" || state === "crashed" || state === "closed") {
          endRecordedPane(context, workspaceId, pane, state);
          continue;
        }
        // No record of an end, or not yet: the next check asks again.
        if (typeof state === "string") continue;
        row = rows.find((candidate) => candidate.target.sessionId === state.replacement);
        if (!row) continue;
      }
      await showOwnerRow(context, owner, workspaceId, pane, row);
    } catch (error) {
      console.warn("A pane open on another device is not readable yet:", error);
    }
  }
}

const inFlight = new Map<string, Promise<LostPaneOutcome>>();

/**
 * Called when a paired pane is reported gone. For an owner that restores its panes, the pane is
 * only lost after two answers from the reachable owner name no replacement. An owner known not to
 * restore gets today's outcome, synchronously; one that cannot be asked yet leaves the pane waiting.
 */
export function settleLostPairedPane(
  context: PairedPaneContext,
  project: PairedPaneProject,
  pane: PairedPaneBinding & { backendSessionId: string },
): "lost" | Promise<LostPaneOutcome> {
  const { workspaceId, remoteWorkspaceId } = project;
  const { sessionId, backendSessionId } = pane;
  // Only an end the owner recorded stops a resume; a pane it merely does not know stays resumable.
  const lose = (end: "exited" | "crashed" | "closed" | null = null): "lost" => {
    // A pane kept as ended is found again by the owner's id, which only a report may have named.
    if (end && lostId && stillBound()) {
      context.dispatch(workspaceId, { type: "PANE_CONTINUITY", sessionId, backendSessionId,
        continuity: session?.continuity ?? null, ownerSessionId: lostId, reconnecting: false });
    }
    if (end) endRecordedPane(context, workspaceId, { sessionId, backendSessionId }, end);
    else context.dispatch(workspaceId, { type: "REMOTE_SESSION_GONE", sessionId, backendSessionId });
    return "lost";
  };
  const hostId = project.target?.kind === "pairedDaemon" ? project.target.hostId : undefined;
  const session = context.getState(workspaceId)?.sessions[sessionId];
  const lostId = pane.ownerSessionId ?? ownerSessionIdOf(session);
  if (!hostId || !remoteWorkspaceId || paneContinuitySupport(hostId) === false) return lose();
  const owner = (context.ownerFor ?? pairedOwner)(hostId);
  if (!owner && hostCannotRestore(hostId)) return lose();

  const key = `${workspaceId}\u0000${sessionId}\u0000${backendSessionId}`;
  const running = inFlight.get(key);
  if (running) return running;

  const stillBound = () => context.getState(workspaceId)?.sessions[sessionId]?.backendSessionId === backendSessionId;
  const wait = (continuity: PaneContinuity | null, ownerSessionId = lostId): LostPaneOutcome => {
    context.dispatch(workspaceId, { type: "PANE_CONTINUITY", sessionId, backendSessionId, continuity,
      ...(ownerSessionId ? { ownerSessionId } : {}), reconnecting: true });
    return "waiting";
  };
  // Asked again once the host is reachable.
  if (!owner) return Promise.resolve(wait(session?.continuity ?? null));
  const epoch = pane.daemonEpoch ?? session?.daemonEpoch ?? null;

  const ask = async (): Promise<LostPaneOutcome> => {
    // The check below reads what the owner said it supports, so that has to be known first.
    await owner.capabilities();
    if (paneContinuitySupport(hostId) === false) return stillBound() ? lose() : "waiting";
    // Without the owner's id nothing proves the pane gone; a later report that carries it can.
    if (!lostId) return stillBound() ? wait(session?.continuity ?? null) : "waiting";
    // Two consecutive answers without the pane, so one stale listing cannot lose it.
    for (let answer = 0; answer < 2; answer += 1) {
      const { sessions: rows, completeness } = await owner.sessions(remoteWorkspaceId);
      if (!stillBound()) return "waiting";
      let row = findReplacementRow(rows, lostId) ?? rows.find((candidate) => candidate.target.sessionId === lostId);
      // A row without a process or a reason does not say that the pane ended.
      if (!row || (!row.running && !row.continuity)) {
        const held = await ownerPaneState(owner, lostId, epoch);
        // A recorded exit is proof by itself; any other absence needs a complete list.
        if (held === "exited" || held === "crashed" || held === "closed") return stillBound() ? lose(held) : "waiting";
        if (held === "present" || (held === "gone" && completeness !== "complete")) {
          return wait(session?.continuity ?? null);
        }
        if (held === "gone") continue;
        row = rows.find((candidate) => candidate.target.sessionId === held.replacement);
        // Replaced but not listed yet: the owner is still starting it.
        if (!row) return wait({ state: "restoring", owned: true });
      }
      if (row.running) {
        // The same process under the same epoch is still there; try again later.
        if (row.target.sessionId === lostId && row.target.daemonEpoch === epoch) return wait(row.continuity ?? null);
        return await followOwnerSession(context, owner, workspaceId, pane, row) ? "rebound" : "waiting";
      }
      if (row.continuity?.state === "restoring") return wait(row.continuity);
      if (resumeUnrecordedPane(context, workspaceId, pane, row)) return "lost";
      // The owner keeps the pane but has no process for it: show why, do not lose it.
      if (row.continuity && isPaneEnded(row.continuity)) {
        context.dispatch(workspaceId, { type: "PANE_CONTINUITY", sessionId, backendSessionId,
          continuity: row.continuity, ownerSessionId: row.target.sessionId, reconnecting: false, ended: true });
        return "waiting";
      }
    }
    return stillBound() ? lose() : "waiting";
  };

  const answer = ask()
    .catch((): LostPaneOutcome => (stillBound() ? wait(session?.continuity ?? null) : "waiting"))
    .finally(() => inFlight.delete(key));
  inFlight.set(key, answer);
  return answer;
}

/**
 * Called when a paired pane's process is reported ended, which does not say how. For a plain shell
 * the owner is asked, because a clean end takes the tab with it; any other pane is shown as exited.
 */
export function settleExitedPairedPane(
  context: PairedPaneContext,
  project: PairedPaneProject,
  pane: PairedPaneBinding & { backendSessionId: string },
): "lost" | Promise<LostPaneOutcome> {
  const { sessionId, backendSessionId } = pane;
  const session = context.getState(project.workspaceId)?.sessions[sessionId];
  const hostId = project.target?.kind === "pairedDaemon" ? project.target.hostId : undefined;
  if (session && isPlainShell(session) && project.remoteWorkspaceId && hostId &&
      paneContinuitySupport(hostId) === true && (pane.ownerSessionId ?? ownerSessionIdOf(session))) {
    return settleLostPairedPane(context, project, pane);
  }
  context.dispatch(project.workspaceId, { type: "REMOTE_SESSION_EXITED", sessionId, backendSessionId });
  return "lost";
}
