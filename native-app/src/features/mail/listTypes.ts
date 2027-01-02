import type { IconName } from "../../ui/icons";

export type UndoSendOutcome = "cancelled" | "tooLate" | "unknown";

export interface UndoSendToastProps {
  readonly delaySeconds: number;
  readonly offsetIndex?: number;
  readonly onUndo: () => Promise<UndoSendOutcome | void> | UndoSendOutcome | void;
  readonly onComplete: () => void;
  readonly offline?: boolean;
  readonly sendingLabel?: string;
  readonly undoLabel?: string;
  readonly offlineLabel?: string;
  /** Injectable clock for deterministic testing. */
  readonly nowMs?: () => number;
  readonly testID?: string;
}

export type CalendarRsvpStatus = "accepted" | "declined" | "tentative" | "needsAction" | null;

export interface CalendarEventItem {
  readonly id: string;
  readonly summary: string;
  readonly dtstart: string;
  readonly dtend?: string;
  readonly all_day: boolean;
  readonly location?: string | null;
  readonly rsvp_status?: CalendarRsvpStatus;
}

export interface CalendarSyncAccount {
  readonly id: string;
  readonly auth_type?: string;
  readonly provider?: string;
}

export interface CalendarSyncResult {
  readonly reauthorize_required: boolean;
  readonly events_upserted: number;
  readonly events_deleted: number;
}

export interface CalendarEventListScreenProps {
  readonly accountId?: string;
  readonly gmailAccounts?: readonly CalendarSyncAccount[];
  readonly listCalendarEvents: (accountId?: string) => Promise<readonly CalendarEventItem[]>;
  readonly syncGoogleCalendar?: (accountId: string) => Promise<CalendarSyncResult>;
  readonly onSelectEvent: (event: CalendarEventItem) => void;
  readonly onCreateEvent: () => void;
  readonly onReauthorize?: () => void;
  readonly onToast?: (kind: "success" | "warning" | "error", message: string) => void;
  /**
   * Native replacement for web `window.addEventListener("calendar-events-changed")`.
   * Returns an unsubscribe function.
   */
  readonly subscribeEventsChanged?: (listener: (changedAccountId?: string) => void) => () => void;
  readonly offline?: boolean;
  readonly locale?: "en" | "ko";
  readonly now?: () => Date;
  readonly testID?: string;
}

export interface OnboardingAccount {
  readonly id: string;
  readonly email: string;
}

export interface OnboardingAccountsListProps {
  readonly accounts: readonly OnboardingAccount[];
  readonly busy?: boolean;
  readonly offline?: boolean;
  readonly error?: string | null;
  readonly onDeleteAccount: (account: OnboardingAccount) => Promise<void> | void;
  readonly deleteIcon?: IconName;
  readonly testID?: string;
}
