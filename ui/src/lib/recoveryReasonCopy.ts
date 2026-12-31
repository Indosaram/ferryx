import { appLanguage, localized, tr } from "../mail/app/i18n/language";
import { isPaneEnded, isPaneEndedByOwner } from "./paneContinuity";
import { isPairedWorkspaceId, isRemoteWorkspaceId } from "./remoteProject";
import { isStandbyBackendSessionId } from "./sessionLifecycle";
import type { TerminalSession } from "./types";
import { userFacingError } from "./userFacingError";

const REASON_COPY_EN: Record<string, string> = {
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

const REASON_COPY_KO: Record<string, string> = {
  identity_conflict: "실행 중인 세션이 이 창과 일치하지 않습니다. 계속하려면 새 셸을 여세요.",
  auth_revoked: "이 컴퓨터의 접근 권한이 취소되었습니다. 다시 연결하려면 다시 페어링하세요.",
  auth_expired: "로그인이 만료되었습니다. 다시 연결하려면 다시 로그인하세요.",
  pairing_revoked: "이 컴퓨터의 연결이 해제되었습니다. 다시 연결하려면 다시 페어링하세요.",
  control_conflict: "이 세션은 다른 기기에서 열려 있습니다.",
  protocol_error: "그 컴퓨터의 Ferryx 버전에서는 이 창에 다시 연결할 수 없습니다. 양쪽 Ferryx를 모두 업데이트하세요.",
  transport: "연결이 끊겼습니다. Ferryx가 계속 다시 시도합니다.",
  owner_unknown: "그 컴퓨터가 이 세션을 확인하기를 기다리는 중입니다.",
  owner_unavailable: "그 컴퓨터가 아직 응답하지 않습니다. Ferryx가 계속 다시 시도합니다.",
  timeout: "그 컴퓨터의 응답이 너무 오래 걸렸습니다. Ferryx가 계속 다시 시도합니다.",
  TIMEOUT: "그 컴퓨터의 응답이 너무 오래 걸렸습니다. 다시 시도해 연결하세요.",
  HOST_UNAVAILABLE: "그 컴퓨터가 아직 응답하지 않습니다. 다시 시도해 연결하세요.",
  OPERATION_OUTCOME_UNKNOWN: "그 컴퓨터가 결과를 확인하기 전에 요청 시간이 초과되었습니다.",
  stream_ended: "출력 스트림이 끝났습니다. Ferryx가 계속 다시 시도합니다.",
  SESSION_EXPIRED: "그 컴퓨터에서 이 세션이 만료되었습니다.",
  SESSION_NOT_FOUND: "그 컴퓨터에서 이 세션이 더 이상 실행되고 있지 않습니다.",
  STALE_EPOCH: "그 컴퓨터가 다시 시작되어 이전 세션이 종료되었습니다.",
  CONTROL_CONFLICT: "이 세션은 다른 기기에서 열려 있습니다.",
  STALE_GENERATION: "다시 연결하는 중 연결 상태가 바뀌었습니다. 다시 시도해 연결하세요.",
  PAIRED_HOST_STALE_GENERATION: "다시 연결하는 중 연결 상태가 바뀌었습니다. 다시 시도해 연결하세요.",
  PAIRED_HOST_UNAUTHORIZED: "그 컴퓨터가 접근을 거부했습니다. 다시 연결하려면 다시 페어링하세요.",
  UNAUTHORIZED: "로그아웃되었습니다. 다시 연결하려면 다시 로그인하세요.",
  PERMISSION_DENIED: "그 컴퓨터가 이 세션에 대한 접근을 거부했습니다.",
  PAIRED_HOST_WRONG_MACHINE: "다른 컴퓨터가 이 세션에 응답했습니다. 연결 설정을 확인한 뒤 다시 시도하세요.",
  PAIRED_HOST_INVALID_RESPONSE: "그 컴퓨터가 Ferryx에서 읽을 수 없는 응답을 보냈습니다. 양쪽 Ferryx를 모두 업데이트하세요.",
  PAIRED_HOST_MIGRATION_PENDING: "그 컴퓨터에서 업데이트를 마무리하는 중입니다. 잠시 후 다시 시도하세요.",
  UNSUPPORTED_PROTOCOL: "그 컴퓨터의 Ferryx 버전에서는 이 창에 다시 연결할 수 없습니다. 양쪽 Ferryx를 모두 업데이트하세요.",
  PAIRED_PROXY_BLOCKED: "이 컴퓨터에서 연결이 차단되어 있습니다.",
  remote_session_gone: "원격 세션이 종료되었습니다.",
  absent: "세션이 더 이상 실행되고 있지 않습니다.",
};

const ACCESS_REFUSALS: ReadonlySet<string> = new Set(["auth_revoked", "pairing_revoked", "PAIRED_HOST_UNAUTHORIZED"]);

/** The other computer refused this one, so only its machine settings can restore the pane. */
export function isAccessRefusal(reason: string | null | undefined): boolean {
  return reason != null && ACCESS_REFUSALS.has(reason);
}

/** SSH has no pairing: the sign-in was refused or the security key no longer matches. */
export function sshAccessRefusedCopy(): string {
  return tr(
    "That computer refused the sign-in, or its security key changed. Check its settings, then retry.",
    "그 컴퓨터가 로그인을 거부했거나 보안 키가 바뀌었습니다. 컴퓨터 설정을 확인한 뒤 다시 시도하세요.",
  );
}

/**
 * Plain sentences for the reason codes recovery owners attach to a pane. Owners report wire
 * codes (`identity_conflict`, `PAIRED_HOST_UNAUTHORIZED`, ...) so logic can branch on them; the
 * pane must never print those codes as its explanation.
 */
const REASON_COPY: Record<string, string> = localized({ en: REASON_COPY_EN, ko: REASON_COPY_KO });

const SSH_ROUTE_COPY_EN: Record<string, string> = {
  SSH_DAEMON_NOT_INSTALLED: "Ferryx isn't installed on that computer yet. Retry to install it.",
  SSH_DAEMON_UPGRADE_REQUIRED: "That computer runs an older Ferryx background service. Restart Ferryx on it to finish the update.",
  SSH_DAEMON_NOT_RUNNING: "Ferryx isn't running on that computer and couldn't be started. Start Ferryx on it, then retry.",
};

const SSH_ROUTE_COPY_KO: Record<string, string> = {
  SSH_DAEMON_NOT_INSTALLED: "그 컴퓨터에 Ferryx가 아직 설치되어 있지 않습니다. 다시 시도해 설치하세요.",
  SSH_DAEMON_UPGRADE_REQUIRED: "그 컴퓨터에서 이전 버전의 Ferryx 백그라운드 서비스가 실행 중입니다. 업데이트를 마치려면 그 컴퓨터에서 Ferryx를 다시 시작하세요.",
  SSH_DAEMON_NOT_RUNNING: "그 컴퓨터에서 Ferryx가 실행되고 있지 않으며 시작하지 못했습니다. 그 컴퓨터에서 Ferryx를 연 뒤 다시 시도하세요.",
};

/** Codes an SSH pane's route to the target's own background service fails with (src-tauri/src/ssh/daemon_route.rs). */
const SSH_ROUTE_COPY: Record<string, string> = localized({ en: SSH_ROUTE_COPY_EN, ko: SSH_ROUTE_COPY_KO });

/** The reason of an SSH pane while the machine is asked what became of its last session. */
export const LAST_SESSION_ASKED = "owner_unknown";

/** An SSH pane that is not connected while nobody could say what became of its terminal, or whether it had one. */
export const TERMINAL_UNCONFIRMED =
  "Ferryx doesn't know what became of this pane's terminal. It looks for a running one on the machine before it starts a new one.";

const SSH_INSTALL_STAGE_COPY_EN: Record<string, string> = {
  release: "This Ferryx build isn't published, and no release to install instead could be found. Check this computer's internet connection, then retry.",
  transport: "The SSH connection failed while installing Ferryx. Check the connection, then retry.",
  download: "That computer couldn't download Ferryx. Check its internet connection, then retry.",
  service: "Ferryx was installed on that computer, but its background service didn't start.",
  verify: "Ferryx was installed on that computer, but this app can't use that version.",
};

const SSH_INSTALL_STAGE_COPY_KO: Record<string, string> = {
  release: "이 Ferryx 빌드가 게시되지 않았고 대신 설치할 릴리스를 찾지 못했습니다. 이 컴퓨터의 인터넷 연결을 확인한 뒤 다시 시도하세요.",
  transport: "Ferryx를 설치하는 중 SSH 연결에 실패했습니다. 연결을 확인한 뒤 다시 시도하세요.",
  download: "그 컴퓨터에서 Ferryx를 다운로드하지 못했습니다. 그 컴퓨터의 인터넷 연결을 확인한 뒤 다시 시도하세요.",
  service: "그 컴퓨터에 Ferryx를 설치했지만 백그라운드 서비스가 시작되지 않았습니다.",
  verify: "그 컴퓨터에 Ferryx를 설치했지만 이 앱에서 사용할 수 없는 버전입니다.",
};

/** What the user can do about each `details.stage` of SSH_NODE_INSTALL_FAILED. */
const SSH_INSTALL_STAGE_COPY: Record<string, string> = localized({ en: SSH_INSTALL_STAGE_COPY_EN, ko: SSH_INSTALL_STAGE_COPY_KO });

const KNOWN_PLAIN_COPY: ReadonlySet<string> = new Set([
  ...Object.values(REASON_COPY_EN),
  ...Object.values(REASON_COPY_KO),
  ...Object.values(SSH_ROUTE_COPY_EN),
  ...Object.values(SSH_ROUTE_COPY_KO),
  ...Object.values(SSH_INSTALL_STAGE_COPY_EN),
  ...Object.values(SSH_INSTALL_STAGE_COPY_KO),
]);

/** Any other output of the installer may hold a path or a secret, so it is only in the copied details. */
function sshInstallFailureReason(details: Record<string, unknown> | undefined): string {
  const known = typeof details?.stage === "string" ? SSH_INSTALL_STAGE_COPY[details.stage] : undefined;
  if (known) return known;
  return tr("Ferryx couldn't be installed on that computer.", "그 컴퓨터에 Ferryx를 설치하지 못했습니다.");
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
    return tr(
      `That computer runs Ferryx background service ${running}, older than its installed ${installed}. Restart Ferryx on it to finish the update.`,
      `그 컴퓨터에서 실행 중인 Ferryx 백그라운드 서비스(${running})가 설치된 버전(${installed})보다 오래되었습니다. 업데이트를 마치려면 그 컴퓨터에서 Ferryx를 다시 시작하세요.`,
    );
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
    return tr(
      `${machine} isn't answering. Check that it is turned on and connected. The project opens by itself once Ferryx reaches it.`,
      `${machine}이(가) 응답하지 않습니다. 켜져 있고 네트워크에 연결되어 있는지 확인하세요. 연결되면 프로젝트가 자동으로 열립니다.`,
    );
  }
  if (isLoginRefused(error)) {
    return tr(
      `Couldn't sign in to ${machine}. Check your SSH login settings and try again.`,
      `${machine}에 로그인하지 못했습니다. SSH 로그인 설정을 확인한 뒤 다시 시도하세요.`,
    );
  }
  return REASON_COPY[error.code] ?? tr(
    `Ferryx couldn't open this project on ${machine}.`,
    `${machine}에서 이 프로젝트를 열지 못했습니다.`,
  );
}

function isCodeLike(reason: string): boolean {
  return !/\s/.test(reason);
}

/**
 * Sentence for a recovery reason. Known codes and authored plain sentences map to localized copy;
 * any unknown code or raw backend message falls back to a plain sentence.
 */
export function recoveryReasonCopy(reason: string | null | undefined): string | null {
  const trimmed = reason?.trim();
  if (!trimmed) return null;
  if (trimmed === TERMINAL_UNCONFIRMED) {
    return tr(
      TERMINAL_UNCONFIRMED,
      "Ferryx가 이 창의 터미널 상태를 확인하지 못했습니다. 새 터미널을 열기 전에 그 컴퓨터에서 실행 중인 터미널을 먼저 찾습니다.",
    );
  }
  const known = REASON_COPY[trimmed] ?? SSH_ROUTE_COPY[trimmed];
  if (known) return known;
  if (KNOWN_PLAIN_COPY.has(trimmed)) return trimmed;
  return tr("Recovery stopped for an unexpected reason.", "예상치 못한 이유로 복구가 중단되었습니다.");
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
  return session.remoteFailure.holder?.trim() || tr("another device", "다른 기기");
}

/** Says how many of the `total` terminals just named another device controls; null when none is known to. */
export function inUseElsewhereCopy(total: number, elsewhere: number): string | null {
  if (elsewhere <= 0) return null;
  if (total === 1) return tr("It is in use on another device.", "다른 기기에서 사용 중입니다.");
  if (elsewhere >= total) return tr("All of them are in use on another device.", "모두 다른 기기에서 사용 중입니다.");
  return elsewhere === 1
    ? tr("1 of them is in use on another device.", "그중 1개가 다른 기기에서 사용 중입니다.")
    : tr(`${elsewhere} of them are in use on another device.`, `그중 ${elsewhere}개가 다른 기기에서 사용 중입니다.`);
}

export function recoveryReasonCode(reason: string | null | undefined): string | null {
  const trimmed = reason?.trim();
  return trimmed && isCodeLike(trimmed) ? trimmed : null;
}

export function formatOutageDuration(ms: number): string {
  const seconds = Math.max(0, Math.floor(ms / 1000));
  const ko = appLanguage() === "ko";
  if (seconds < 60) return ko ? `${seconds}초` : `${seconds}s`;
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return ko ? `${minutes}분` : `${minutes}m`;
  const hours = Math.floor(minutes / 60);
  const rest = minutes % 60;
  if (ko) return rest === 0 ? `${hours}시간` : `${hours}시간 ${rest}분`;
  return rest === 0 ? `${hours}h` : `${hours}h ${rest}m`;
}
