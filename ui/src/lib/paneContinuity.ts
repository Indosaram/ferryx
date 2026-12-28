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

/** The owner keeps the pane but could not bring its process back. */
export function isPaneEnded(continuity: PaneContinuity | null | undefined): boolean {
  return continuity?.state === "failed" || continuity?.state === "interrupted";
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
  if (session.lifecycle !== "exited") return null;
  if (continuity.reason === OWNER_ENDED_REASON) return "This terminal ended on the computer that ran it.";
  const reason = continuity.reason ? ` (${continuity.reason})` : "";
  if (continuity.state === "failed") return `This terminal could not be restored${reason}.`;
  if (continuity.state === "interrupted") return `This terminal was interrupted${reason}.`;
  return null;
}

// What each owner host last advertised, so a host without the capability keeps the old behavior
// without another round trip.
const hostSupport = new Map<string, boolean>();

export function notePaneContinuitySupport(hostId: string, capabilities: readonly string[]): void {
  hostSupport.set(hostId, capabilities.includes(PANE_CONTINUITY_CAPABILITY));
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
