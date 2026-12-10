// Undo send through the backend scheduler (contract C5). A delayed send is a `ScheduleSend`
// row due at now + the undo delay, so it is delivered by the daemon even when the pane that
// queued it unmounts or the window closes; Undo cancels the row with `CancelScheduledSend`.

import type { ComposeEmailRequest, SendLaterItem, SendLaterRequest } from "./types";

export interface UndoSendApi {
  scheduleSend(request: SendLaterRequest): Promise<SendLaterItem>;
  cancelScheduledSend(id: string): Promise<unknown>;
  listScheduledSends(accountId?: string): Promise<SendLaterItem[]>;
}

/** The `ScheduleSend` request that delivers `request` `delaySeconds` from `nowMs`. */
export function undoSendRequest(request: ComposeEmailRequest, delaySeconds: number, nowMs: number): SendLaterRequest {
  // The backend refuses a time that is not in the future; one second keeps a clock tick safe.
  const delayMs = Math.max(1, Math.round(delaySeconds)) * 1000;
  return { ...request, scheduled_at: new Date(nowMs + delayMs).toISOString() };
}

/** Hands a delayed send to the backend scheduler; answers the scheduled row's id. */
export async function queueUndoableSend(
  api: UndoSendApi,
  request: ComposeEmailRequest,
  delaySeconds: number,
  nowMs = Date.now(),
): Promise<string> {
  const item = await api.scheduleSend(undoSendRequest(request, delaySeconds, nowMs));
  return item.id;
}

export type UndoOutcome = "cancelled" | "tooLate";

/**
 * Cancels a delayed send. `tooLate` when the row is no longer pending (the scheduler already
 * picked it up): the caller must not offer the message back as unsent.
 */
export async function undoQueuedSend(api: UndoSendApi, id: string, accountId?: string): Promise<UndoOutcome> {
  const answer = await api.cancelScheduledSend(id);
  if (answer && typeof answer === "object" && "cancelled" in answer) {
    return (answer as { cancelled?: unknown }).cancelled === false ? "tooLate" : "cancelled";
  }
  // An older backend answers `{}` whether or not a row changed: confirm against the list.
  try {
    const rows = await api.listScheduledSends(accountId);
    const row = rows.find((candidate) => candidate.id === id);
    if (row && row.status !== "pending" && row.status !== "cancelled") return "tooLate";
  } catch {
    // The cancel itself succeeded; the confirmation is best effort.
  }
  return "cancelled";
}
