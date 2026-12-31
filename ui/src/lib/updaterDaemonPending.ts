import { invoke } from "@tauri-apps/api/core";
import { tr } from "../mail/app/i18n/language";

/**
 * Pending daemon update (todo 9). The update is installed, but the running background service
 * speaks another protocol and still owns terminals. It retires by itself when its last terminal
 * closes; ending those terminals early needs the user's confirmation of an exact count, and an
 * unknown count is never consent.
 */
export type DaemonUpdatePending = {
  runningVersion: string | null;
  /** Live sessions from control Inventory; null when they cannot be counted. */
  liveSessions: number | null;
};

export type RestartPreviousOutcome =
  | { outcome: "accepted"; live: number }
  | { outcome: "countChanged"; live: number | null }
  | { outcome: "refused"; code: string }
  | { outcome: "unavailable" };

export const DAEMON_UPDATE_PENDING = "DAEMON_UPDATE_PENDING";

/** Reads the structured details of a DAEMON_UPDATE_PENDING error; null for any other error. */
export function daemonUpdatePendingFrom(error: {
  code: string;
  details?: Record<string, unknown>;
}): DaemonUpdatePending | null {
  if (error.code !== DAEMON_UPDATE_PENDING) return null;
  const details = error.details ?? {};
  const live = details.liveSessions;
  const version = details.runningVersion;
  return {
    runningVersion: typeof version === "string" ? version : null,
    liveSessions: typeof live === "number" && Number.isInteger(live) && live >= 0 ? live : null,
  };
}

/** The restart button is enabled only for a known count. */
export function canRestartPreviousTerminals(pending: DaemonUpdatePending): boolean {
  return pending.liveSessions !== null;
}

export function pendingUpdateMessage(pending: DaemonUpdatePending): string {
  if (pending.liveSessions === null) {
    return tr(
      "Update installed. The previous version cannot be managed from this version and keeps running until its terminals close.",
      "업데이트가 설치되었습니다. 이전 버전은 이 버전에서 관리할 수 없으며, 실행 중인 터미널이 닫힐 때까지 계속 실행됩니다.",
    );
  }
  const n = pending.liveSessions;
  return tr(
    `Update installed; ${n} ${n === 1 ? "terminal" : "terminals"} still running on the previous version`,
    `업데이트가 설치되었습니다. 이전 버전에서 터미널 ${n}개가 계속 실행 중입니다.`,
  );
}

export function restartConfirmMessage(n: number): string {
  return tr(
    `End ${n} running ${n === 1 ? "terminal" : "terminals"} on the previous version and restart them on this version?`,
    `이전 버전에서 실행 중인 터미널 ${n}개를 종료하고 이 버전으로 다시 시작하시겠습니까?`,
  );
}

/**
 * Sends control Shutdown { confirm_live_sessions: n } once. Refuses locally, with no backend call,
 * when the count is unknown.
 */
export async function restartPreviousTerminals(
  pending: DaemonUpdatePending,
): Promise<RestartPreviousOutcome> {
  if (pending.liveSessions === null) return { outcome: "unavailable" };
  return invoke<RestartPreviousOutcome>("cmd_daemon_restart_previous_terminals", {
    confirmLiveSessions: pending.liveSessions,
  });
}

/** Re-reads the pending state after the count changed. */
export async function rereadDaemonUpdatePending(): Promise<DaemonUpdatePending> {
  const status = await invoke<{ runningVersion: string | null; liveSessions: number | null }>(
    "cmd_daemon_update_pending_status",
  );
  return { runningVersion: status.runningVersion, liveSessions: status.liveSessions };
}
