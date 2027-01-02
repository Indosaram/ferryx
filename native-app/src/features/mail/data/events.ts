/** What the mail engine reports (`MailEvent` of crates/ferryx-mail/src/host.rs). */
export type MailEvent =
  | { kind: "accountsChanged"; accountId: string }
  | { kind: "authRequired"; accountId: string; provider: string; reason: string }
  | { kind: "authRefreshSucceeded"; accountId: string }
  | { kind: "authSignInFailed"; state: string }
  | { kind: "newMail"; accountId: string; emailId: string; messageId: string; sender: string; subject: string; cursor: number; epoch: number }
  | { kind: "scheduler"; event: SchedulerEvent; itemId: string; accountId?: string | null; emailId?: string | null; error?: string | null }
  | { kind: "sync"; accountId: string; state: "started" | "finished" | "error"; error?: string | null }
  /** The server refused a change that had been made offline, for good. */
  | { kind: "mutationFailed"; accountId: string; emailIds: readonly string[]; op: string; error: string }
  | { kind: "pendingMutations"; accountId: string; state: "queued" | "flushed" }
  | { kind: "connection"; accountId: string; connected: boolean }
  | { kind: "calendarAutoDeclined"; accountId: string; count: number }
  | { kind: "rsvpReply"; accountId: string; state: "failed" | "drained"; eventId: string; summary: string; error?: string | null }
  | { kind: "unreadChanged"; totalUnread: number }
  | { kind: "otpDetected"; accountId: string; emailId: string; sender: string; subject: string; code: string; expiresAtMs: number }
  | { kind: "backfill"; accountId: string; state: "started" | "progress" | "completed" | "error"; completed: number; total: number; error?: string | null }
  | { kind: "outbox"; accountId: string; state: "queued" | "flushed" | "failed"; count: number; error?: string | null }
  | { kind: "importProgress"; accountId: string; state: "started" | "progress" | "completed" | "error"; processed: number; total: number; imported: number; error?: string | null }
  | { kind: "behaviorPrefsChanged" }
  | { kind: "lifecycle"; state: Lifecycle; generation: number }
  | { kind: "agentStream"; sessionId: string; event: "chunk" | "complete" | "error"; content?: string | null; error?: string | null }
  | { kind: "gatekeeperPending"; accountId: string; senderEmail: string; senderName?: string | null; emailId?: string; subject?: string; pendingCount: number };

export type SchedulerEvent =
  | "sendLaterSent"
  | "sendLaterFailed"
  | "sendLaterUncertain"
  | "reminderTriggered"
  | "snoozeTriggered"
  | "agentSendQueued"
  | "agentSendSent"
  | "agentSendCancelled"
  | "agentSendFailed";

export type Lifecycle = "disabled" | "starting" | "ready" | "draining" | "stopped" | "failed";
