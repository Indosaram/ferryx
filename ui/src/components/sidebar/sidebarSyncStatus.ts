import { reconnectingText } from "../../lib/supervisorConnection";
import type { AccountSidebarSyncReason, AccountSidebarSyncStatus } from "../../lib/accountSidebarSync";

/**
 * Why the sidebar may not match the account's document or the lane holder's state. A placeholder
 * project whose machine is offline is not a reason here: its own row already says so.
 */
export type SidebarSyncReason =
  | "signedOut"
  | "accountTooOld"
  | "accountUnreachable"
  | "holderUnreachable"
  | "serviceTooOld"
  | "rejected";

/** Published in the sidebar snapshot as the optional `syncStatus`; absent while everything is synced. */
export type SidebarSyncStatus = { readonly reason: SidebarSyncReason };

export type SidebarSyncInput = {
  /** The account sidebar store's status and reason; null or absent when this desktop syncs with no account. */
  readonly account?: { readonly status: AccountSidebarSyncStatus; readonly reason: AccountSidebarSyncReason } | null;
  /** The last lane listing found no reachable holder (`SUPERVISOR_STANDBY` / `SUPERVISOR_UNAVAILABLE`). */
  readonly laneHolderUnreachable?: boolean;
  /**
   * A background service predates the account sidebar: this machine's daemon lacks
   * `closeWorkspaceSessionsV1`, or the lane holder answered without key format 2. Named only while
   * an account is in use; a signed-out desktop keeps today's local sidebar.
   */
  readonly serviceTooOld?: boolean;
};

function accountReason(status: AccountSidebarSyncStatus | undefined): SidebarSyncReason | null {
  switch (status) {
    case "unauthorized":
      return "signedOut";
    case "unsupported":
      return "accountTooOld";
    case "offline":
      return "accountUnreachable";
    // `signedOut` is a desktop with no account at all, which keeps today's local sidebar; the
    // others are in step or about to be (`connecting`, `conflictRetrying` retries on its own).
    case "synced":
    case "connecting":
    case "conflictRetrying":
    case "signedOut":
    case undefined:
      return null;
    default: {
      const unknown: never = status;
      return unknown;
    }
  }
}

/** The one reason the footer names, the one affecting the most rows first; undefined when synced. */
export function sidebarSyncStatus({ account, laneHolderUnreachable = false, serviceTooOld = false }: SidebarSyncInput): SidebarSyncStatus | undefined {
  const accountInUse = account !== null && account !== undefined && account.status !== "signedOut";
  const reason = accountReason(account?.status)
    ?? (laneHolderUnreachable ? "holderUnreachable" : null)
    ?? (serviceTooOld && accountInUse ? "serviceTooOld" : null)
    ?? (account?.reason === "rejected" ? "rejected" : null);
  return reason ? { reason } : undefined;
}

const REASON_TEXT = new Map<string, string>([
  ["signedOut", "signed out"],
  ["accountTooOld", "account server too old"],
  ["accountUnreachable", "account server unreachable"],
  ["serviceTooOld", "background service needs an update"],
  ["rejected", "a change was refused"],
]);

/** The footer line. A supervisor out of touch only reads as reconnecting; a reason from a newer desktop that this build does not know reads as plain "Not synced". */
export function sidebarSyncText(status: SidebarSyncStatus): string {
  if (status.reason === "holderUnreachable") return reconnectingText();
  const detail = REASON_TEXT.get(status.reason);
  return detail ? `Not synced: ${detail}` : "Not synced";
}

/** Wire guard for a published snapshot. Any string reason passes, so a newer desktop's reason still parses. */
export function isSidebarSyncStatus(value: unknown): value is SidebarSyncStatus {
  return value !== null && typeof value === "object" && !Array.isArray(value)
    && typeof (value as { reason?: unknown }).reason === "string";
}
