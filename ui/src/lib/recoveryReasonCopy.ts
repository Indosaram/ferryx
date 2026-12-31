import { isPaneEnded, isPaneEndedByOwner } from "./paneContinuity";
import { isPairedWorkspaceId, isRemoteWorkspaceId } from "./remoteProject";
import { isStandbyBackendSessionId } from "./sessionLifecycle";
import type { TerminalSession } from "./types";
import { userFacingError } from "./userFacingError";

const REASON_COPY: Record<string, string> = {
  identity_conflict: "The running session no longer matches this pane. Open a new shell to continue.",
  auth_revoked: "Access to this computer was revoked. Pair it again to reconnect.",
  auth_expired: "Your sign-in expired. Sign in again to reconnect.",
  pairing_revoked: "This computer is no longer paired. Pair it again to reconnect.",
  control_conflict: "This session is open on another device.",
  protocol_error: "This computer runs a Ferryx version that can't reconnect to this pane. Update Ferryx on both sides.",
  transport: "The connection dropped. Ferryx keeps trying.",
  owner_unknown: "Waiting for that computer to confirm this session.",
  owner_unavailable: "That computer isn't answering yet. Ferryx keeps trying.",
  timeout: "That computer took too long to answer. Ferryx keeps trying.",
  TIMEOUT: "That computer took too long to answer. Retry to reconnect.",
  HOST_UNAVAILABLE: "That computer isn't answering yet. Retry to reconnect.",
  OPERATION_OUTCOME_UNKNOWN: "The request timed out before that computer confirmed the result.",
  stream_ended: "The output stream ended. Ferryx keeps trying.",
  SESSION_EXPIRED: "This session expired on that computer.",
  SESSION_NOT_FOUND: "This session is no longer running on that computer.",
  STALE_EPOCH: "That computer restarted and its earlier session ended.",
  CONTROL_CONFLICT: "This session is open on another device.",
  STALE_GENERATION: "The connection changed while reconnecting. Retry to reconnect.",
  PAIRED_HOST_STALE_GENERATION: "The connection changed while reconnecting. Retry to reconnect.",
  PAIRED_HOST_UNAUTHORIZED: "That computer refused access. Pair it again to reconnect.",
  UNAUTHORIZED: "You were signed out. Sign in again to reconnect.",
  PERMISSION_DENIED: "That computer refused access to this session.",
  PAIRED_HOST_WRONG_MACHINE: "A different computer answered for this session. Check the pairing and retry.",
  PAIRED_HOST_INVALID_RESPONSE: "That computer sent an answer Ferryx couldn't read. Update Ferryx on both sides.",
  PAIRED_HOST_MIGRATION_PENDING: "That computer is finishing an update. Retry in a moment.",
  UNSUPPORTED_PROTOCOL: "That computer runs a Ferryx version that can't reconnect to this pane. Update Ferryx on both sides.",
  PAIRED_PROXY_BLOCKED: "The paired connection is blocked on this computer.",
  remote_session_gone: "The remote session has ended.",
  absent: "The session is no longer running.",
};

const ACCESS_REFUSALS: ReadonlySet<string> = new Set(["auth_revoked", "pairing_revoked", "PAIRED_HOST_UNAUTHORIZED"]);

/** The other computer refused this one, so only its machine settings can restore the pane. */
export function isAccessRefusal(reason: string | null | undefined): boolean {
  return reason != null && ACCESS_REFUSALS.has(reason);
}

/** SSH has no pairing: the sign-in was refused or the security key no longer matches. */
export function sshAccessRefusedCopy(): string {
  return "That computer refused the sign-in, or its security key changed. Check its settings, then retry.";
}

/**
 * Plain sentences for the reason codes recovery owners attach to a pane. Owners report wire
 * codes (`identity_conflict`, `PAIRED_HOST_UNAUTHORIZED`, ...) so logic can branch on them; the
 * pane must never print those codes as its explanation.
 */
const SSH_ROUTE_COPY: Record<string, string> = {
  SSH_DAEMON_NOT_INSTALLED: "Ferryx isn't installed on that computer yet. Retry to install it.",
  SSH_DAEMON_UPGRADE_REQUIRED: "That computer runs an older Ferryx background service. Restart Ferryx on it to finish the update.",
  SSH_DAEMON_NOT_RUNNING: "Ferryx isn't running on that computer and couldn't be started. Start Ferryx on it, then retry.",
};

/** The reason of an SSH pane while the machine is asked what became of its last session. */
export const LAST_SESSION_ASKED = "owner_unknown";

/** An SSH pane that is not connected while nobody could say what became of its terminal, or whether it had one. */
export const TERMINAL_UNCONFIRMED =
  "Ferryx doesn't know what became of this pane's terminal. It looks for a running one on the machine before it starts a new one.";

/** What the user can do about each `details.stage` of SSH_NODE_INSTALL_FAILED. */
const SSH_INSTALL_STAGE_COPY: Record<string, string> = {
  release: "This Ferryx build isn't published, and no release to install instead could be found. Check this computer's internet connection, then retry.",
  transport: "The SSH connection failed while installing Ferryx. Check the connection, then retry.",
  download: "That computer couldn't download Ferryx. Check its internet connection, then retry.",
  service: "Ferryx was installed on that computer, but its background service didn't start.",
  verify: "Ferryx was installed on that computer, but this app can't use that version.",
};

const KNOWN_PLAIN_COPY: ReadonlySet<string> = new Set([
  ...Object.values(REASON_COPY),
  ...Object.values(SSH_ROUTE_COPY),
  ...Object.values(SSH_INSTALL_STAGE_COPY),
]);

/** Any other output of the installer may hold a path or a secret, so it is only in the copied details. */
function sshInstallFailureReason(details: Record<string, unknown> | undefined): string {
  const known = typeof details?.stage === "string" ? SSH_INSTALL_STAGE_COPY[details.stage] : undefined;
  if (known) return known;
  return "Ferryx couldn't be installed on that computer.";
}

/**
 * The pane reason for a failed spawn: plain copy for an SSH route code, a plain fallback otherwise.
 * An outdated background service names both versions when the error carries them.
 */
export function spawnFailureReason(error: { code: string; message: string; details?: Record<string, unknown> }): string {
  if (error.code === "SSH_NODE_INSTALL_FAILED") return sshInstallFailureReason(error.details);
  const copy = SSH_ROUTE_COPY[error.code];
  if (!copy) {
    return REASON_COPY[error.code] ?? userFacingError(error);
  }
  const running = error.details?.runningVersion;
  const installed = error.details?.installedVersion;
  if (error.code === "SSH_DAEMON_UPGRADE_REQUIRED" && typeof running === "string" && typeof installed === "string") {
    return `That computer runs Ferryx background service ${running}, older than its installed ${installed}. Restart Ferryx on it to finish the update.`;
  }
  return copy;
}

type MachineError = { code: string; message: string; details?: Record<string, unknown> };

const MACHINE_UNREACHABLE_CODES = new Set(["TIMEOUT", "HOST_UNAVAILABLE", "PAIRED_HOST_UNAVAILABLE"]);

// What ssh itself prints, always in English, when it never got a session.
const SSH_NO_ANSWER = /Connection (?:refused|timed out|reset|closed)|No route to host|(?:Network|Host) is (?:unreachable|down)|Could not resolve hostname|kex_exchange_identification|banner exchange/i;

const SSH_LOGIN_REFUSED = /permission denied \(|too many authentication failures|host key verification failed|remote host identification has changed/i;

/** Whether an SSH login was refused, by the rule of the daemon (`ferryx_ssh::tunnel::is_login_refused`). */
export function isLoginRefused(error: MachineError): boolean {
  const { stage, exitCode, stderr } = error.details ?? {};
  return stage === "authentication" || (exitCode === 255 && typeof stderr === "string" && SSH_LOGIN_REFUSED.test(stderr));
}

/** Whether the machine could not be reached at all, unlike one that answered and refused. */
export function isMachineUnreachable(error: MachineError): boolean {
  if (MACHINE_UNREACHABLE_CODES.has(error.code)) return true;
  const { stage, exitCode, stderr } = error.details ?? {};
  // Detecting the machine relabels a timed out connection as `environment` and keeps its message.
  return stage === "transport" ||
    (stage === "environment" && exitCode == null && /^SSH .*timed out$/.test(error.message)) ||
    (exitCode === 255 && typeof stderr === "string" && SSH_NO_ANSWER.test(stderr) &&
      !/Permission denied|authentication fail|Host key verification/i.test(stderr));
}

/** Why a project on `machine` could not be opened, without the wire code or raw backend text. */
export function projectConnectFailureCopy(error: MachineError, machine: string): string {
  if (isMachineUnreachable(error)) {
    return `${machine} isn't answering. Check that it is turned on and connected. The project opens by itself once Ferryx reaches it.`;
  }
  if (isLoginRefused(error)) {
    return `Couldn't sign in to ${machine}. Check your SSH login settings and try again.`;
  }
  return REASON_COPY[error.code] ?? `Ferryx couldn't open this project on ${machine}.`;
}

function isCodeLike(reason: string): boolean {
  return !/\s/.test(reason);
}

/**
 * Sentence for a recovery reason. Known codes and authored plain sentences map to plain copy;
 * any unknown code or raw backend message falls back to a plain sentence.
 */
export function recoveryReasonCopy(reason: string | null | undefined): string | null {
  const trimmed = reason?.trim();
  if (!trimmed) return null;
  if (trimmed === TERMINAL_UNCONFIRMED) {
    return TERMINAL_UNCONFIRMED;
  }
  const known = REASON_COPY[trimmed] ?? SSH_ROUTE_COPY[trimmed];
  if (known) return known;
  if (KNOWN_PLAIN_COPY.has(trimmed)) return trimmed;
  return "Recovery stopped for an unexpected reason.";
}

/**
 * Whether another device controls this pane of a paired machine or an SSH project, whose machine
 * therefore refused to attach it here. An SSH pane carries the refusal only in its connection state.
 */
export function isOpenElsewhere(session: TerminalSession): boolean {
  const { recoveryState, remoteFailure } = session;
  if (isStandbyBackendSessionId(session.backendSessionId) || isPaneEndedByOwner(session) ||
      (session.lifecycle === "exited" && isPaneEnded(session.continuity))) return false;
  if (recoveryState?.phase === "blocked") {
    return recoveryState.reason === "CONTROL_CONFLICT" &&
      (isPairedWorkspaceId(session.workspaceId) || isRemoteWorkspaceId(session.workspaceId));
  }
  return isRemoteWorkspaceId(session.workspaceId) && session.remoteConnectionState === "disconnected" &&
    remoteFailure?.message === "CONTROL_CONFLICT" && (recoveryState == null || recoveryState.phase === "recovering");
}

/**
 * Who controls a pane that this computer may take over, or null when the pane is not held or its
 * machine doesn't offer that.
 */
export function paneHolder(session: TerminalSession): string | null {
  if (!isOpenElsewhere(session) || session.remoteFailure?.takeover !== true) return null;
  return session.remoteFailure.holder?.trim() || "another device";
}

/** Says how many of the `total` terminals just named another device controls; null when none is known to. */
export function inUseElsewhereCopy(total: number, elsewhere: number): string | null {
  if (elsewhere <= 0) return null;
  if (total === 1) return "It is in use on another device.";
  if (elsewhere >= total) return "All of them are in use on another device.";
  return elsewhere === 1
    ? "1 of them is in use on another device."
    : `${elsewhere} of them are in use on another device.`;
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
