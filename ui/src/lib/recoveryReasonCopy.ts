/**
 * Plain sentences for the reason codes recovery owners attach to a pane. Owners report wire
 * codes (`identity_conflict`, `PAIRED_HOST_UNAUTHORIZED`, ...) so logic can branch on them; the
 * pane must never print those codes as its explanation.
 */
const REASON_COPY: Record<string, string> = {
  identity_conflict: "The running session no longer matches this pane. Open a new shell to continue.",
  auth_revoked: "Access to this machine was revoked. Pair it again to reconnect.",
  auth_expired: "Your sign-in expired. Sign in again to reconnect.",
  pairing_revoked: "This machine is no longer paired. Pair it again to reconnect.",
  control_conflict: "This session is open on another device.",
  protocol_error: "This machine runs a Ferryx version that can't reconnect to this pane. Update Ferryx on both sides.",
  transport: "The connection dropped. Ferryx keeps trying.",
  owner_unknown: "Waiting for the machine to confirm this session.",
  owner_unavailable: "The machine isn't answering yet. Ferryx keeps trying.",
  timeout: "The machine took too long to answer. Ferryx keeps trying.",
  stream_ended: "The output stream ended. Ferryx keeps trying.",
  SESSION_EXPIRED: "This session expired on the machine.",
  CONTROL_CONFLICT: "This session is open on another device.",
  STALE_GENERATION: "The connection changed while reconnecting. Retry to reconnect.",
  PAIRED_HOST_STALE_GENERATION: "The connection changed while reconnecting. Retry to reconnect.",
  PAIRED_HOST_UNAUTHORIZED: "This machine refused access. Pair it again to reconnect.",
  UNAUTHORIZED: "You were signed out. Sign in again to reconnect.",
  PERMISSION_DENIED: "This machine refused access to this session.",
  PAIRED_HOST_WRONG_MACHINE: "A different machine answered for this session. Check the pairing and retry.",
  PAIRED_HOST_INVALID_RESPONSE: "The machine sent an answer Ferryx couldn't read. Update Ferryx on both sides.",
  PAIRED_HOST_MIGRATION_PENDING: "The machine is finishing an update. Retry in a moment.",
  UNSUPPORTED_PROTOCOL: "This machine runs a Ferryx version that can't reconnect to this pane. Update Ferryx on both sides.",
  PAIRED_PROXY_BLOCKED: "The paired connection is blocked on this computer.",
  remote_session_gone: "The remote session has ended.",
  absent: "The session is no longer running.",
};

function isCodeLike(reason: string): boolean {
  return !/\s/.test(reason);
}

/**
 * Sentence for a recovery reason. Known codes map to copy; an unknown code becomes a generic
 * sentence (the code stays available to callers for a tooltip); text that is already a
 * sentence (an IPC message) passes through unchanged.
 */
export function recoveryReasonCopy(reason: string | null | undefined): string | null {
  const trimmed = reason?.trim();
  if (!trimmed) return null;
  const known = REASON_COPY[trimmed];
  if (known) return known;
  if (isCodeLike(trimmed)) return "Recovery stopped for an unexpected reason.";
  return trimmed;
}

export function recoveryReasonCode(reason: string | null | undefined): string | null {
  const trimmed = reason?.trim();
  return trimmed && isCodeLike(trimmed) ? trimmed : null;
}

export function formatOutageDuration(ms: number): string {
  const seconds = Math.max(0, Math.floor(ms / 1000));
  if (seconds < 60) return `${seconds}s`;
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `${minutes}m`;
  const hours = Math.floor(minutes / 60);
  const rest = minutes % 60;
  return rest === 0 ? `${hours}h` : `${hours}h ${rest}m`;
}
