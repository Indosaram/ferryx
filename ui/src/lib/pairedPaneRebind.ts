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
import { disconnectedGenerationFloor, remoteHighWater } from "./pairedGenerationFence";
import { coalesceListCalls } from "./sshRecovery";
import { isStandbyBackendSessionId } from "./sessionLifecycle";
import { describeTerminal, getTerminalRemoteStatus, pairedTerminalReattach, replacementSessionId, toIpcError } from "./tauri";
import type { OwnerSessionRef, PairedSessionStatus, PaneContinuity, TerminalRemoteStatus, TerminalSession } from "./types";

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
  /** The owner's session that was lost, when the report carried it. */
  owner?: OwnerSessionRef | null;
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

function ownerSessionOf(session: TerminalSession | undefined): OwnerSessionRef | null {
  const sessionId = ownerSessionIdOf(session);
  return sessionId ? { sessionId, daemonEpoch: session?.daemonEpoch ?? null } : null;
}

/** The session a report is about; the epoch the pane knows completes only a report about its own session. */
function reportedSession(pane: PairedPaneBinding, session: TerminalSession | undefined): OwnerSessionRef | null {
  const shown = ownerSessionOf(session);
  return pane.owner && (pane.owner.daemonEpoch || pane.owner.sessionId !== shown?.sessionId) ? pane.owner : shown;
}

/**
 * `owner` as the pane records it: with the epoch of its proxy while that serves this session, and
 * without one after the pane moved to another session, which then has no proxy here yet.
 */
function recordedSession(session: TerminalSession | undefined, owner: OwnerSessionRef): OwnerSessionRef {
  const shown = ownerSessionOf(session);
  const proxyEpoch = session?.daemonEpoch ?? null;
  const isServed = shown ? shown.sessionId === owner.sessionId : owner.daemonEpoch === proxyEpoch;
  return { sessionId: owner.sessionId, daemonEpoch: isServed ? proxyEpoch : null };
}

/**
 * This computer has no proxy of the session the pane names: it is bound to the owner's id, which the
 * daemon here cannot attach, or moved to a session it was not adopted for yet.
 */
export function isUnadoptedPane(session: TerminalSession): boolean {
  if (!session.backendSessionId || !isPairedWorkspaceId(session.workspaceId)) return false;
  return ownerSessionIdOf(session) === session.backendSessionId ||
    (!!session.ownerSessionId && !session.daemonEpoch && !isStandbyBackendSessionId(session.backendSessionId));
}

/**
 * The pane under another session of its owner. What it knew, its proxy included, was about the former
 * one, so it waits until the owner has been asked about this one.
 */
export function movedToOwnerSession(session: TerminalSession, ownerSessionId: string): TerminalSession {
  const moved: TerminalSession = { ...session, ownerSessionId, daemonEpoch: null };
  return isUnadoptedPane(moved) ? {
    ...moved, continuity: null, recoveryState: null, backendUnavailableReason: null, remoteFailure: null,
    remoteConnectionState: "reconnecting", ...(session.lifecycle === "exited" ? { lifecycle: "starting" as const } : {}),
  } : moved;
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

/** Gives this computer a proxy of the owner's session in `row`; null incarnation when it is not known yet. */
async function attachOwnerSession(
  owner: Pick<PairedOwnerAdapter, "context">,
  row: OwnerSessionRow,
): Promise<{ backendSessionId: string; incarnation: string | null }> {
  const backendSessionId = await pairedTerminalReattach({ ...owner.context, target: row.target });
  const details = await describeTerminal(backendSessionId).catch(() => null);
  return { backendSessionId, incarnation: details?.incarnation ?? null };
}

/**
 * A proxy of the live session `ownerSessionId` of the machine that owns `workspaceId`, for a pane that
 * is told its conversation runs there. Null when that machine does not list it as running.
 */
export async function adoptOwnerSession(
  workspaceId: string,
  ownerSessionId: string,
): Promise<{ backendSessionId: string; incarnation: string | null; row: OwnerSessionRow } | null> {
  const startup = resolvePairedStartup(workspaceId);
  const owner = startup?.kind === "pairedDaemon" ? pairedOwner(startup.hostId) : null;
  if (startup?.kind !== "pairedDaemon" || !owner) return null;
  const { sessions } = await owner.sessions(startup.remoteWorkspaceId);
  const row = sessions.find((candidate) => candidate.target.sessionId === ownerSessionId);
  return row?.running ? { ...(await attachOwnerSession(owner, row)), row } : null;
}

/** A pane whose machine refuses to attach it here, for example while another device controls it. */
export function refusedPane(session: TerminalSession, reason: string, failure: TerminalRemoteStatus["failure"]): TerminalSession {
  const highWater = remoteHighWater(session);
  const floor = Math.max(disconnectedGenerationFloor(session) ?? 0, highWater);
  return {
    ...session,
    recoveryState: { phase: "blocked", reason },
    backendUnavailableReason: reason,
    remoteConnectionState: "disconnected",
    reconnectLifecycle: "failed",
    remoteFailure: failure,
    ...(highWater > 0 ? { remoteHighWaterGeneration: highWater } : {}),
    remoteDisconnectedAfterGeneration: floor,
  };
}

const REFUSAL_RETRY_MIN_MS = 250;
const REFUSAL_RETRY_MAX_MS = 10_000;
/** A daemon that answers with an error may have lost the proxy for good. */
const REFUSAL_ERROR_RETRY_MAX_MS = 5 * 60_000;

/**
 * Marks a pane that was just given its proxy when another device controls it: the refusal may have
 * been announced before the pane had the proxy, or before this window listened, and is not announced
 * again. The proxy is asked until its machine has answered it or an announcement reached the pane.
 */
export async function showRefusal(
  context: PairedPaneContext, workspaceId: string, sessionId: string, retryMs = REFUSAL_RETRY_MIN_MS,
): Promise<void> {
  const given = context.getState(workspaceId)?.sessions[sessionId];
  if (!given?.backendSessionId) return;
  const { backendSessionId } = given;
  let paired: PairedSessionStatus | null | undefined;
  let isAnswered = false;
  let retryMaxMs = REFUSAL_RETRY_MAX_MS;
  try {
    ({ paired } = await getTerminalRemoteStatus(backendSessionId));
    isAnswered = paired?.state !== "reconnecting";
  } catch (error) {
    retryMaxMs = REFUSAL_ERROR_RETRY_MAX_MS;
    console.warn("Could not read who controls a pane:", error);
  }
  const state = context.getState(workspaceId);
  const session = state?.sessions[sessionId];
  if (!state || !session || session.backendSessionId !== backendSessionId || session.recoveryState) return;
  const isAnnounced = session.remoteConnectionState !== given.remoteConnectionState || session.remoteGeneration !== given.remoteGeneration;
  if (!isAnswered) {
    if (isAnnounced) return;
    await new Promise((resolve) => setTimeout(resolve, retryMs));
    if (context.getState(workspaceId)?.sessions[sessionId]?.backendSessionId !== backendSessionId) return;
    return showRefusal(context, workspaceId, sessionId, Math.min(retryMs * 2, retryMaxMs));
  }
  const failure = paired?.state === "disconnected" ? paired.failure : null;
  if (failure?.message !== "CONTROL_CONFLICT") return;
  // An announcement since then may be newer than this answer, or older: it is asked again.
  if (isAnnounced) return showRefusal(context, workspaceId, sessionId);
  context.dispatch(workspaceId, { type: "RESTORE_WORKSPACE", state: {
    ...state, sessions: { ...state.sessions, [sessionId]: refusedPane(session, failure.message, failure) },
  } });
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
  const { backendSessionId, incarnation } = await attachOwnerSession(owner, row);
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
    incarnation,
    clearAgent: plainShell,
    ownerSessionId: row.target.sessionId,
    continuity: row.continuity ?? null,
    ...(!plainShell && row.agentType ? { agentType: row.agentType } : {}),
    ...(!plainShell && providerSession ? { providerSession } : {}),
  });
  void showRefusal(context, workspaceId, pane.sessionId);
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
    continuity: null, owner: recordedSession(session, row.target), reconnecting: false });
  context.dispatch(workspaceId, { type: "REMOTE_SESSION_GONE", sessionId, backendSessionId });
  return true;
}

/** What became of a pane on its owner. */
type OwnerPane =
  | { kind: "running" | "stopped"; row: OwnerSessionRow }
  | { kind: "restoring"; continuity: PaneContinuity; owner: OwnerSessionRef }
  /** The owner's record of the end, which needs no list. */
  | { kind: "ended"; end: "exited" | "crashed" | "closed"; owner: OwnerSessionRef }
  /** The owner does not know the pane; proof only together with a complete list. */
  | { kind: "absent" }
  /** The owner still holds the pane without saying what it does. */
  | { kind: "unclear" };

const ownerRow = (rows: readonly OwnerSessionRow[], ownerSessionId: string): OwnerSessionRow | undefined =>
  findReplacementRow(rows, ownerSessionId) ?? rows.find((row) => row.target.sessionId === ownerSessionId);

/** What a row says by itself. Null when it only says that nothing runs: the owner's record says why. */
function rowPane(row: OwnerSessionRow | undefined): OwnerPane | null {
  if (row?.running) return { kind: "running", row };
  if (row?.continuity?.state === "restoring") {
    return { kind: "restoring", continuity: row.continuity, owner: row.target };
  }
  return row && isPaneEnded(row.continuity) ? { kind: "stopped", row } : null;
}

/**
 * The one place that decides what became of a pane, from the owner's rows and, when they do not
 * say, from its record. Every reader shows the answer with `showOwnerPane`.
 */
async function readOwnerPane(
  owner: Pick<PairedOwnerAdapter, "session">,
  rows: readonly OwnerSessionRow[],
  lost: OwnerSessionRef,
): Promise<OwnerPane> {
  const row = ownerRow(rows, lost.sessionId);
  const told = rowPane(row);
  if (told) return told;
  const asked: OwnerSessionRef = row?.target ?? lost;
  const record = await ownerPaneState(owner, asked.sessionId, asked.daemonEpoch);
  if (typeof record === "object") {
    // Replaced but not listed as running yet: the owner is still starting it.
    const next = rows.find((candidate) => candidate.target.sessionId === record.replacement);
    return rowPane(next) ?? { kind: "restoring", continuity: { state: "restoring", owned: true },
      owner: next?.target ?? { sessionId: record.replacement, daemonEpoch: null } };
  }
  if (record === "gone") return { kind: "absent" };
  return record === "present" ? { kind: "unclear" } : { kind: "ended", end: record, owner: asked };
}

/** Shows what became of a pane; one its owner did not account for keeps what it shows. */
async function showOwnerPane(
  context: PairedPaneContext,
  owner: PairedOwnerAdapter,
  workspaceId: string,
  pane: PairedPaneBinding & { backendSessionId: string },
  state: OwnerPane,
): Promise<LostPaneOutcome> {
  const { sessionId, backendSessionId } = pane;
  const shown = context.getState(workspaceId)?.sessions[sessionId];
  if (shown?.backendSessionId !== backendSessionId) return "waiting";
  switch (state.kind) {
    case "running":
      return await followOwnerSession(context, owner, workspaceId, pane, state.row) ? "rebound" : "waiting";
    case "restoring":
      context.dispatch(workspaceId, { type: "PANE_CONTINUITY", sessionId, backendSessionId,
        continuity: state.continuity, owner: recordedSession(shown, state.owner), reconnecting: true });
      return "waiting";
    case "stopped": {
      const { continuity = null, target } = state.row;
      if (resumeUnrecordedPane(context, workspaceId, pane, state.row)) return "lost";
      if (shown.lifecycle !== "exited" || shown.continuity?.state !== continuity?.state ||
          shown.continuity?.reason !== continuity?.reason) {
        // The owner keeps the pane but has no process for it: show why, do not lose it.
        context.dispatch(workspaceId, { type: "PANE_CONTINUITY", sessionId, backendSessionId,
          continuity, owner: recordedSession(shown, target), reconnecting: false, ended: true });
      }
      return "waiting";
    }
    case "ended":
      // A pane kept as ended is found again by the owner's id, which only a report may have named.
      if (shown.ownerSessionId !== state.owner.sessionId) {
        context.dispatch(workspaceId, { type: "PANE_CONTINUITY", sessionId, backendSessionId,
          continuity: shown.continuity ?? null, owner: recordedSession(shown, state.owner), reconnecting: false });
      }
      endRecordedPane(context, workspaceId, pane, state.end);
      return "lost";
    case "absent":
    case "unclear":
      return "waiting";
  }
}

/**
 * Shows a pane without a process here as its owner's list says. One the list does not account for
 * is settled with the owner, like a pane reported lost.
 */
export async function readListedPane(
  context: PairedPaneContext,
  owner: PairedOwnerAdapter,
  project: PairedPaneProject,
  pane: PairedPaneBinding & { backendSessionId: string },
  { sessions: rows, completeness }: Pick<OwnerSessionList, "sessions" | "completeness">,
): Promise<void> {
  const { workspaceId } = project;
  const bound = context.getState(workspaceId)?.sessions[pane.sessionId];
  const lost = reportedSession(pane, bound);
  if (!project.remoteWorkspaceId || !lost || bound?.backendSessionId !== pane.backendSessionId) return;
  const isShownEnded = bound.continuity?.reason === OWNER_ENDED_REASON && lost.sessionId === ownerSessionIdOf(bound);
  if (isShownEnded && completeness !== "complete") return;
  const told = rowPane(ownerRow(rows, lost.sessionId));
  if (told) {
    await showOwnerPane(context, owner, workspaceId, pane, told);
  } else if (!isShownEnded || bound.lifecycle !== "exited") {
    await settleLostPairedPane({ ...context, ownerFor: () => owner }, project, { ...pane, owner: lost });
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
      readListedPane(context, shared, project, pane, list)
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
    const shown = ownerSessionOf(current());
    if (!shown) continue;
    try {
      const listed = ownerRow(rows, shown.sessionId);
      if (listed?.running && listed.target.sessionId === shown.sessionId) continue;
      const state = await readOwnerPane(owner, rows, shown);
      // No record of an end, or not yet: the next check asks again.
      if (current()) await showOwnerPane(context, owner, workspaceId, pane, state);
    } catch (error) {
      console.warn("A pane open on another device is not readable yet:", error);
    }
  }
}

const inFlight = new Map<string, Promise<LostPaneOutcome>>();

/**
 * Called when a paired pane is reported gone. It is only lost after two complete answers from the
 * reachable owner name neither it nor a replacement; an owner that cannot be asked yet leaves the
 * pane waiting. `whenNotRestored` is the outcome for an owner that turns out not to restore panes.
 */
export function settleLostPairedPane(
  context: PairedPaneContext,
  project: PairedPaneProject,
  pane: PairedPaneBinding & { backendSessionId: string },
  whenNotRestored?: () => "lost",
): "lost" | Promise<LostPaneOutcome> {
  const { workspaceId, remoteWorkspaceId } = project;
  const { sessionId, backendSessionId } = pane;
  // Only an end the owner recorded stops a resume; a pane it merely does not know stays resumable.
  const lose = (): "lost" => {
    context.dispatch(workspaceId, { type: "REMOTE_SESSION_GONE", sessionId, backendSessionId });
    return "lost";
  };
  const hostId = project.target?.kind === "pairedDaemon" ? project.target.hostId : undefined;
  const session = context.getState(workspaceId)?.sessions[sessionId];
  const lost = reportedSession(pane, session);
  if (!hostId || !remoteWorkspaceId) return lose();
  const owner = (context.ownerFor ?? pairedOwner)(hostId);
  if (!owner && hostCannotRestore(hostId)) return lose();

  const key = `${workspaceId}\u0000${sessionId}\u0000${backendSessionId}`;
  const running = inFlight.get(key);
  if (running) return running;

  const stillBound = () => context.getState(workspaceId)?.sessions[sessionId]?.backendSessionId === backendSessionId;
  const wait = (continuity = session?.continuity ?? null): LostPaneOutcome => {
    // A running pane's last answer explains nothing about this wait, and `isAwaitingOwner` would not
    // ask again for a pane that still carries it.
    const kept = continuity?.state === "restoring" || session?.lifecycle === "exited" ? continuity : null;
    context.dispatch(workspaceId, { type: "PANE_CONTINUITY", sessionId, backendSessionId, continuity: kept,
      ...(lost ? { owner: recordedSession(session, lost) } : {}), reconnecting: true });
    return "waiting";
  };
  // Asked again once the host is reachable.
  if (!owner) return Promise.resolve(wait());

  const ask = async (): Promise<LostPaneOutcome> => {
    // The checks below read what the owner said it supports, so that has to be known first.
    await owner.capabilities();
    if (!stillBound()) return "waiting";
    const restoresNothing = paneContinuitySupport(hostId) === false;
    if (restoresNothing && whenNotRestored) return whenNotRestored();
    // Without the owner's id nothing proves the pane gone; a later report that carries it can, but
    // an owner that keeps no panes never explains one either.
    if (!lost) return restoresNothing ? lose() : wait();
    // Two consecutive answers without the pane, so one stale listing cannot lose it.
    for (let answer = 0; answer < 2; answer += 1) {
      const { sessions: rows, completeness } = await owner.sessions(remoteWorkspaceId);
      if (!stillBound()) return "waiting";
      const state = await readOwnerPane(owner, rows, lost);
      if (!stillBound()) return "waiting";
      if (state.kind === "absent" && completeness === "complete") continue;
      if (state.kind === "absent" || state.kind === "unclear") return wait();
      // The same process under the same epoch is still there; try again later.
      if (state.kind === "running" && state.row.target.sessionId === lost.sessionId &&
          state.row.target.daemonEpoch === lost.daemonEpoch && !(session && isUnadoptedPane(session))) {
        return wait(null);
      }
      return await showOwnerPane(context, owner, workspaceId, { sessionId, backendSessionId }, state);
    }
    return lose();
  };

  const answer = ask()
    .catch((): LostPaneOutcome => (stillBound() ? wait() : "waiting"))
    .finally(() => inFlight.delete(key));
  inFlight.set(key, answer);
  return answer;
}

/**
 * Called when a paired pane's process is reported ended, which does not say how. For a plain shell
 * the owner is asked, because a clean end takes the tab with it, also while it has not said yet
 * whether it keeps records; any other pane is shown as exited.
 */
export function settleExitedPairedPane(
  context: PairedPaneContext,
  project: PairedPaneProject,
  pane: PairedPaneBinding & { backendSessionId: string },
): "lost" | Promise<LostPaneOutcome> {
  const { sessionId, backendSessionId } = pane;
  const session = context.getState(project.workspaceId)?.sessions[sessionId];
  const hostId = project.target?.kind === "pairedDaemon" ? project.target.hostId : undefined;
  const showExited = (): "lost" => {
    context.dispatch(project.workspaceId, { type: "REMOTE_SESSION_EXITED", sessionId, backendSessionId });
    return "lost";
  };
  if (!session || !isPlainShell(session) || !project.remoteWorkspaceId || !hostId ||
      !reportedSession(pane, session) || paneContinuitySupport(hostId) === false ||
      (!(context.ownerFor ?? pairedOwner)(hostId) && hostCannotRestore(hostId))) return showExited();
  return settleLostPairedPane(context, project, pane, showExited);
}
