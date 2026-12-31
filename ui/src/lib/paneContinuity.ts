/** What a client does with the owning daemon's continuity record of a pane. Shared by paired and local panes. */
import { PANE_CONTINUITY_CAPABILITY, type PaneContinuity, type TerminalSession } from "./types";

const REMOTE_SESSION_GONE_CODES = new Set(["SESSION_EXPIRED", "SESSION_NOT_FOUND", "STALE_EPOCH"]);

export function isRemoteSessionGoneCode(code: string | null | undefined): boolean {
  return typeof code === "string" && REMOTE_SESSION_GONE_CODES.has(code.trim());
}

/** The owning daemon restores this pane itself, so this client never resumes or replaces it on its own. */
export function isOwnerManagedPane(session: Pick<TerminalSession, "continuity">): boolean {
  return session.continuity?.owned === true;
}

export function isPaneRestoring(session: Pick<TerminalSession, "continuity">): boolean {
  return session.continuity?.state === "restoring";
}

/** The owner no longer lists a pane it would have restored: it was closed or exited there. */
export const OWNER_ENDED_REASON = "endedByOwner";

/** The owner could not save its record of a running pane yet; it keeps trying. */
const NOT_SAVED_REASON = "notSaved";

export function isPaneUnsaved(continuity: PaneContinuity | null | undefined): boolean {
  return continuity?.reason === NOT_SAVED_REASON;
}

/** The daemon can never resume this agent, so it refuses every Retry. */
const AGENT_NOT_RESUMABLE_REASON = "agentNotResumable";

/** The owner's layout names the pane, but the owner has no record of what ran in it. */
export const NO_RECORD_REASON = "noRecord";

/** The owner cannot restore this pane itself, because it never recorded it; the client may. */
export function isPaneUnrecorded(continuity: PaneContinuity | null | undefined): boolean {
  return continuity?.state === "interrupted" && !continuity.owned && continuity.reason === NO_RECORD_REASON;
}

/** Whether an ended pane has a Retry the owner may accept. */
export function canRetryPane(continuity: PaneContinuity | null | undefined): boolean {
  return isPaneEnded(continuity) && continuity?.reason !== AGENT_NOT_RESUMABLE_REASON && continuity?.reason !== OWNER_ENDED_REASON;
}

/** Every reason the daemon gives (its `pane_continuity` module), in plain words. */
const REASON_NOTICES = new Map<string, string>([
  [OWNER_ENDED_REASON, "This terminal ended on the computer that ran it."],
  [NOT_SAVED_REASON, "This terminal stopped before it could be saved."],
  [AGENT_NOT_RESUMABLE_REASON, "This agent cannot be resumed automatically."],
  ["accountMissing", "The account this agent used is no longer available."],
  ["agentNotInstalled", "The agent is not installed on this computer."],
  ["conversationMissing", "The agent's conversation could not be found."],
  ["cwdMismatch", "The agent's conversation belongs to a different folder."],
  ["cwdMissing", "The folder this terminal was in no longer exists."],
  ["endedAtShutdown", "The agent ended when Ferryx shut down."],
  [NO_RECORD_REASON, "Ferryx has no saved record of this terminal."],
  ["olderVersionRan", "An older version of Ferryx ran since, so this terminal was not restored."],
  ["processSurvived", "The previous process of this terminal is still running."],
  ["restoreAttemptsExhausted", "This terminal could not be restored after several attempts."],
  ["spawnFailed", "This terminal could not be started again."],
  ["workspaceMissing", "The project of this terminal is no longer available."],
  ["worktreeMissing", "The worktree of this terminal no longer exists."],
]);

/**
 * The end a not-found answer names. After `crashed` the owner may offer the pane again when it
 * starts next, or it is too old to say; only a person closes such a pane's tab.
 */
export function recordedEnd(details: Record<string, unknown> | null | undefined): "closed" | "exited" | "crashed" | null {
  if (details?.paneEnded === "closed") return "closed";
  if (details?.paneEnded !== "exited") return null;
  return details.paneMayReturn === false ? "exited" : "crashed";
}

/** The owner keeps the pane but could not bring its process back. */
export function isPaneEnded(continuity: PaneContinuity | null | undefined): boolean {
  return continuity?.state === "failed" || continuity?.state === "interrupted";
}

/** The owner recorded that the process ended. */
export function isPaneEndedByOwner(session: Pick<TerminalSession, "continuity" | "lifecycle">): boolean {
  return session.lifecycle === "exited" && session.continuity?.reason === OWNER_ENDED_REASON;
}

export function findReplacementRow<Row extends { continuity?: PaneContinuity | null }>(
  rows: readonly Row[],
  lostSessionId: string,
): Row | undefined {
  return rows.find((row) => row.continuity?.recoveredFrom === lostSessionId);
}

/**
 * What a pane says about its restore. A running pane that was interrupted already says so in its
 * own output, so only a pane with no process repeats it.
 */
export function paneContinuityNotice(
  session: Pick<TerminalSession, "continuity" | "lifecycle">,
): string | null {
  const continuity = session.continuity;
  if (!continuity) return null;
  if (continuity.state === "restoring") return "Restoring this terminal...";
  if (session.lifecycle !== "exited") {
    return isPaneUnsaved(continuity) ? "This terminal will not be restored after a crash." : null;
  }
  if (!isPaneEnded(continuity) && continuity.reason !== OWNER_ENDED_REASON) return null;
  return REASON_NOTICES.get(continuity.reason ?? "") ??
    (continuity.state === "failed" ? "This terminal could not be restored." : "This terminal was interrupted.");
}

// What each owner host last advertised, so a host without the capability keeps the old behavior
// without another round trip.
const hostSupport = new Map<string, boolean>();
const gainListeners = new Set<(hostId: string) => void>();
const capabilityListeners = new Set<(hostId: string, capabilities: readonly string[]) => void>();

export function notePaneContinuitySupport(hostId: string, capabilities: readonly string[]): void {
  const gained = hostSupport.get(hostId) === false && capabilities.includes(PANE_CONTINUITY_CAPABILITY);
  hostSupport.set(hostId, capabilities.includes(PANE_CONTINUITY_CAPABILITY));
  if (gained) for (const listener of [...gainListeners]) listener(hostId);
  for (const listener of [...capabilityListeners]) listener(hostId, capabilities);
}

/** Tells every answer of a paired machine about what it can do. */
export function onHostCapabilities(listener: (hostId: string, capabilities: readonly string[]) => void): () => void {
  capabilityListeners.add(listener);
  return () => { capabilityListeners.delete(listener); };
}

/** Tells when a host that lacked the capability has it, as after an update. */
export function onPaneContinuityGained(listener: (hostId: string) => void): () => void {
  gainListeners.add(listener);
  return () => { gainListeners.delete(listener); };
}

export function paneContinuitySupport(hostId: string): boolean | undefined {
  return hostSupport.get(hostId);
}

export function resetPaneContinuitySupport(): void {
  hostSupport.clear();
}

/** A refused Retry in plain words. Only an agent that outlived its pane is named by the owner. */
export function paneRetryRefusal(code: unknown, details: unknown, fallback: string): string {
  if (code !== "PANE_NOT_RESTORABLE" && code !== "AGENT_SESSION_CONFLICT") return fallback;
  const { survivorPid, survivorCommand } = (details ?? {}) as { survivorPid?: unknown; survivorCommand?: unknown };
  const named = [
    typeof survivorCommand === "string" ? survivorCommand : "",
    typeof survivorPid === "number" ? `pid ${survivorPid}` : "",
  ].filter(Boolean).join(", ");
  if (!named) return "This terminal cannot be restored right now.";
  return `An agent (${named}) is still running. End that process, then Retry. Closing this pane ends it only if the process is this pane's own.`;
}
