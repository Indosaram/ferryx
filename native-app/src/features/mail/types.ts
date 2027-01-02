import type { IconName } from "../../ui/icons";

/**
 * Shared types and props interfaces for Mail, Search, Snooze, Undo Send,
 * Calendar parity list, and Onboarding Accounts list.
 */

export type SmartSectionKey = "pinned" | "personal" | "notification" | "newsletter" | "promotion";

export type MailRowDensity = "default" | "compact";

export interface MailSender {
  readonly email: string;
  readonly name?: string;
}

export interface MailSummary {
  readonly id: string;
  readonly sender: MailSender;
  readonly subject: string;
  readonly snippet?: string;
  readonly receivedAtLabel: string;
  readonly is_unread: boolean;
  readonly is_pinned?: boolean;
  readonly smart_category?: string | null;
}

export type CollapsedSectionMap = Partial<Record<SmartSectionKey, boolean>>;

export type SwipeLeftAction = "archive" | "delete";
export type SwipeRightAction = "read" | "unread";

export interface MailIconSlots {
  readonly pinned: IconName;
  readonly personal: IconName;
  readonly notification: IconName;
  readonly newsletter: IconName;
  readonly promotion: IconName;
  readonly archive: IconName;
  readonly delete: IconName;
  readonly markRead: IconName;
  readonly markUnread: IconName;
  readonly filter: IconName;
  readonly clock: IconName;
  readonly search: IconName;
  readonly calendar: IconName;
  readonly trash: IconName;
}

export interface SmartInboxStrings {
  readonly loading: string;
  readonly loadingSlow: string;
  readonly emptyTitle: string;
  readonly emptyMessage: string;
  readonly errorFallback: string;
  readonly retry: string;
  readonly offlineNotice: string;
  readonly done: string;
  readonly unread: string;
  readonly archive: string;
  readonly deleteLabel: string;
  readonly markRead: string;
  readonly markUnread: string;
  readonly sections: Record<SmartSectionKey, string>;
  readonly sectionHeaderA11y: (label: string, total: number, unread: number, expanded: boolean) => string;
  readonly doneA11y: (label: string, count: number) => string;
  readonly movedFocusA11y: (subject: string, sectionLabel: string) => string;
}

export interface SmartInboxScreenProps {
  readonly emails: readonly MailSummary[];
  readonly pinnedIds?: ReadonlySet<string>;
  readonly loading: boolean;
  readonly loadingSlow?: boolean;
  readonly refreshing?: boolean;
  readonly error?: string | null;
  readonly offline?: boolean;
  readonly density?: MailRowDensity;
  /**
   * Optional persisted collapsed state so remounting does not reset toggles
   * (fixes contract defect where collapsed state was ephemeral).
   */
  readonly initialCollapsed?: CollapsedSectionMap;
  readonly onCollapsedChange?: (next: CollapsedSectionMap) => void;
  readonly onPressEmail: (email: MailSummary) => void;
  readonly onArchiveSection?: (section: SmartSectionKey, emailIds: readonly string[]) => Promise<void> | void;
  readonly onSwipeLeft?: (email: MailSummary) => Promise<void> | void;
  readonly onSwipeRight?: (email: MailSummary) => Promise<void> | void;
  readonly swipeLeftAction?: SwipeLeftAction;
  readonly swipeRightAction?: SwipeRightAction;
  readonly onRefresh?: () => void;
  readonly onRetry?: () => void;
  /** Optional focused email ID to announce section handoff on pin/unpin. */
  readonly focusedEmailId?: string | null;
  readonly icons?: Partial<MailIconSlots>;
  readonly strings?: Partial<SmartInboxStrings>;
  readonly testID?: string;
}

export interface SwipeableRowProps {
  readonly children: React.ReactNode;
  readonly disabled?: boolean;
  readonly onSwipeLeft?: () => void;
  readonly onSwipeRight?: () => void;
  readonly leftAction?: SwipeLeftAction;
  readonly rightAction?: SwipeRightAction;
  readonly leftLabel?: string;
  readonly rightLabel?: string;
  readonly leftIcon?: IconName;
  readonly rightIcon?: IconName;
  readonly testID?: string;
}

export interface SearchFilters {
  readonly from?: string;
  readonly to?: string;
  readonly hasAttachment?: boolean;
  readonly isUnread?: boolean;
  readonly isStarred?: boolean;
  readonly dateFrom?: string;
  readonly dateTo?: string;
}

export interface SearchScreenProps {
  readonly query: string;
  readonly onQueryChange: (query: string) => void;
  readonly onSubmitSearch: (query: string, filters: SearchFilters) => void;
  readonly filters: SearchFilters;
  readonly onFiltersChange: (filters: SearchFilters) => void;
  readonly recentSearches: readonly string[];
  readonly contacts: readonly string[];
  readonly folderNames?: readonly string[];
  readonly results: readonly MailSummary[];
  readonly loading: boolean;
  readonly loadingSlow?: boolean;
  readonly error?: string | null;
  readonly offline?: boolean;
  readonly onPressResult: (email: MailSummary) => void;
  readonly onRetry?: () => void;
  readonly icons?: Partial<MailIconSlots>;
  readonly testID?: string;
}

export type SnoozeQuickOptionKey =
  | "laterToday"
  | "tomorrowMorning"
  | "tomorrowEvening"
  | "thisWeekend"
  | "nextWeek"
  | "nextMonth";

export interface SnoozePickerSheetProps {
  readonly visible: boolean;
  readonly onClose: () => void;
  readonly onSnooze: (isoString: string) => Promise<void> | void;
  readonly onValidationError?: (message: string) => void;
  readonly loading?: boolean;
  readonly error?: string | null;
  readonly offline?: boolean;
  /** Injectable clock for deterministic testing. */
  readonly now?: () => Date;
  readonly testID?: string;
}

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

/**
 * Unshown UI module interfaces imported by the provided shared components.
 * Listed here so the TypeScript contract is explicit for integration.
 */
export interface ExternalTextFieldProps {
  readonly testID?: string;
  readonly label?: string;
  readonly placeholder?: string;
  readonly value: string;
  readonly onChangeText: (text: string) => void;
  readonly onSelectionChange?: (event: { nativeEvent: { selection: { start: number; end: number } } }) => void;
  readonly onFocus?: () => void;
  readonly onBlur?: () => void;
  readonly error?: string;
  readonly disabled?: boolean;
  readonly code?: boolean;
  readonly autoCapitalize?: "none" | "sentences" | "words" | "characters";
  readonly autoComplete?: string;
  readonly autoCorrect?: boolean;
  readonly returnKeyType?: "done" | "search" | "go" | "next" | "send";
  readonly onSubmitEditing?: () => void;
  readonly accessibilityLabel?: string;
}
