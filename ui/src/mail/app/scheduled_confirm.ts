// Scheduled mail on a phone with its own mail engine. The phone cannot be relied on to be running
// at the due time, so a send further away than the undo window is a `confirm` row: the user is
// notified and sends it. A transport without local notifications (desktop, a paired computer's
// mail) keeps the scheduler sending on its own.

import type { TFunction } from "i18next";
import { getMailTransport, type MailTransport } from "../shellTransport";
import { isAndroid } from "./utils/platform";

export const SCHEDULE_CHANGED_EVENT = "ferryx-mail:schedule-changed";

export type PhoneMail = MailTransport & Required<Pick<MailTransport, "syncScheduleNotifications" | "setOutboxNotice">>;

export function phoneMail(): PhoneMail | null {
  const transport = getMailTransport();
  return transport.syncScheduleNotifications && transport.setOutboxNotice ? (transport as PhoneMail) : null;
}

/** The `mode` of a user-scheduled send; empty where the scheduler sends it. */
export function scheduleMode(scheduledAt: string, undoDelaySeconds: number, nowMs = Date.now()): { mode?: "confirm" } {
  const longerThanUndo = new Date(scheduledAt).getTime() - nowMs > Math.max(0, undoDelaySeconds) * 1000;
  return phoneMail() && longerThanUndo ? { mode: "confirm" } : {};
}

/** What the schedule picker states before a phone schedule is confirmed. */
export function phoneScheduleNotice(t: TFunction): string | undefined {
  if (!phoneMail()) return undefined;
  const notice = t("scheduleConfirm.notice");
  return isAndroid() ? `${notice} ${t("scheduleConfirm.noticeAndroid")}` : notice;
}

/** A scheduled row was added, moved or removed: the notifications must follow. */
export function announceScheduleChanged(): void {
  window.dispatchEvent(new CustomEvent(SCHEDULE_CHANGED_EVENT));
}
