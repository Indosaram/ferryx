import type { MailError } from "../mail/data/errors";

export type CalendarView = "month" | "week" | "day" | "agenda" | "year";
export type MobileCalendarView = "day" | "agenda";
export type CalendarRenderer = "year" | "mobileDay" | "grid";
export type WeekStart = 0 | 1 | 6;
export type NavigateAction = "PREV" | "NEXT" | "TODAY";
export type CalendarLocale = "ko" | "en-US";
export type RecurringEditScope = "single" | "all";
export type RecurringPromptMode = "edit" | "delete";

export type CalendarEventType = "default" | "focusTime" | "outOfOffice";

export interface CalendarAccount {
  readonly id: string;
  readonly email: string;
  readonly auth_type?: string;
  readonly provider?: string;
}

/**
 * CHECK: CalendarInfo shape is NOT SHOWN in the contract.
 * `CalendarGrid.tsx` filters by `account_id`, checks `readOnlyCalendarIds.has(resource.google_calendar_id)`,
 * and passes `target_calendar_id` to `updateCalendarEvent`. Confirm whether `id` and `google_calendar_id`
 * are distinct fields on calendar records from the backend.
 */
export interface CalendarInfo {
  readonly id: string;
  readonly account_id: string;
  readonly google_calendar_id?: string;
  readonly summary: string;
  readonly color?: string;
  readonly read_only?: boolean;
  readonly active: boolean;
}

export interface CalendarCategory {
  readonly name: string;
  readonly color: string;
}

export interface CalendarEvent {
  readonly id: string;
  readonly account_id: string;
  readonly summary: string;
  readonly description?: string;
  readonly dtstart: string;
  readonly dtend?: string;
  readonly location?: string;
  readonly all_day: boolean;
  readonly color?: string;
  readonly calendar_color?: string;
  readonly google_calendar_id?: string;
  readonly category?: string;
  readonly event_type?: CalendarEventType | (string & {});
  readonly recurrence_rule?: string;
  readonly recurring_event_id?: string;
  readonly hangout_link?: string;
  readonly attendees_json?: string;
  readonly uid?: string;
  readonly travel_time_minutes?: number;
  readonly time_zone?: string;
}

export interface AttendeeSummary {
  readonly total: number;
  readonly accepted: number;
  readonly declined: number;
  readonly pending: number;
}

export interface NormalizedCalendarEvent {
  readonly id: string;
  readonly title: string;
  readonly start: Date;
  readonly end: Date;
  readonly allDay: boolean;
  readonly resource: CalendarEvent;
}

export type EventColorStyle =
  | { readonly kind: "token"; readonly token: "status-working" | "status-warning" }
  | { readonly kind: "hex"; readonly backgroundColor: string; readonly textColor: "#1f2937" | "#ffffff" | "#fff" };

export interface EventStyleDescriptor {
  readonly color: EventColorStyle;
  readonly isSelected: boolean;
  readonly isReadOnly: boolean;
  readonly isRecurring: boolean;
  readonly hasVideoLink: boolean;
  readonly badge: "ooo" | "focus" | null;
  readonly attendees: AttendeeSummary | null;
}

export interface QuickAddPreview {
  readonly summary: string;
  readonly start: string;
  readonly end: string;
  readonly location?: string;
  readonly isAssumed?: boolean;
}

export interface CalendarPreferences {
  readonly weekStart: WeekStart;
  readonly hideWeekends: boolean;
  readonly selectedTimezone: string;
  readonly workingHoursStart: string;
  readonly workingHoursEnd: string;
}

/**
 * CHECK: `idempotency_key` is not in the web contract (§11), which had no offline queue or
 * idempotent retry support. Confirm the native/backend API accepts or ignores `idempotency_key`.
 */
export interface CreateCalendarEventInput {
  readonly account_id: string;
  readonly summary: string;
  readonly description?: string;
  readonly dtstart: string;
  readonly dtend?: string;
  readonly location?: string;
  readonly all_day: boolean;
  readonly color?: string;
  readonly time_zone?: string;
  readonly calendar_id?: string;
  readonly category?: string;
  readonly travel_time_minutes?: number;
  readonly event_type?: string;
  readonly idempotency_key?: string;
}

export interface UpdateCalendarEventInput {
  readonly event_id: string;
  readonly summary: string;
  readonly description?: string;
  readonly location?: string;
  readonly dtstart: string;
  readonly dtend?: string;
  readonly all_day: boolean;
  readonly time_zone?: string;
  readonly edit_scope?: RecurringEditScope;
  readonly target_calendar_id?: string;
  readonly idempotency_key?: string;
}

export interface DeleteCalendarEventInput {
  readonly event_id: string;
  readonly account_id: string;
  readonly edit_scope?: RecurringEditScope;
  readonly idempotency_key?: string;
}

export type OfflineMutation =
  | {
      readonly kind: "create";
      readonly idempotencyKey: string;
      readonly enqueuedAt: number;
      readonly attempts: number;
      readonly payload: CreateCalendarEventInput;
    }
  | {
      readonly kind: "update";
      readonly idempotencyKey: string;
      readonly enqueuedAt: number;
      readonly attempts: number;
      readonly payload: UpdateCalendarEventInput;
    }
  | {
      readonly kind: "delete";
      readonly idempotencyKey: string;
      readonly enqueuedAt: number;
      readonly attempts: number;
      readonly payload: DeleteCalendarEventInput;
    };

export interface CalendarSearchState {
  readonly query: string;
  readonly results: readonly CalendarEvent[];
  readonly focused: boolean;
  readonly searching: boolean;
  readonly activeResultIndex: number;
}

export interface CalendarQuickAddState {
  readonly text: string;
  readonly preview: QuickAddPreview | null;
}

export interface CalendarState {
  readonly view: CalendarView;
  readonly date: Date;
  readonly paneWidth: number | null;
  readonly windowWidth: number;
  readonly isMobile: boolean;
  readonly sidebarVisible: boolean;
  readonly loading: boolean;
  readonly syncing: boolean;
  readonly reauthRequired: boolean;
  readonly accountId: string;
  readonly accounts: readonly CalendarAccount[];
  readonly calendars: readonly CalendarInfo[];
  readonly categories: readonly CalendarCategory[];
  readonly events: readonly CalendarEvent[];
  readonly selectedEventIds: readonly string[];
  readonly altKeyPressed: boolean;
  readonly preferences: CalendarPreferences;
  readonly search: CalendarSearchState;
  readonly quickAdd: CalendarQuickAddState;
  readonly inFlightActions: readonly string[];
  readonly isOnline: boolean;
  readonly offlineQueue: readonly OfflineMutation[];
  readonly lastError: MailError | null;
}

export interface SidebarAccountGroup {
  readonly account: CalendarAccount | null;
  readonly reauthBadge: boolean;
  readonly calendars: readonly CalendarInfo[];
}

export type ToastKind = "success" | "warning" | "error";

export interface ToastFallback {
  readonly en: string;
  readonly ko: string;
}

/** Matches `Clock` from `../../../connection/types` (source not shown). */
export interface CalendarClock {
  now(): number;
  after(ms: number, fn: () => void): () => void;
}

export interface IdGenerator {
  nextId(): string;
}

/**
 * CHECK: Exact storage key strings (`MAIL_CALENDAR_WEEK_START_STORAGE_KEY`, etc.) and storage
 * engine (`getMailItem`) are NOT SHOWN in contract §12.
 */
export interface CalendarStorageKeys {
  readonly weekStart: string;
}

export interface CalendarStorage {
  getItem(key: string): string | null;
  setItem?(key: string, value: string): void;
}

/**
 * CHECK: `date-fns-tz` (`toZonedTime` / `fromZonedTime`) is NOT SHOWN.
 * Injected here so timezone conversion is testable and fixes Defect #5.
 */
export interface TimezoneConverter {
  localTimezone(): string;
  toZonedTime(utcDate: Date, timezone: string): Date;
  fromZonedTime(zonedDate: Date, timezone: string): Date;
}

/**
 * CHECK: `date-fns` locale formatters are NOT SHOWN.
 * Injected to format toolbar labels and event ranges without external runtime dependencies.
 */
export interface CalendarDateFormatter {
  formatMonthYear(date: Date, locale: CalendarLocale): string;
  formatWeekRange(start: Date, end: Date, locale: CalendarLocale): string;
  formatDayFull(date: Date, locale: CalendarLocale): string;
  formatYear(date: Date, locale: CalendarLocale): string;
  formatEventDay(date: Date, timezone: string, locale: CalendarLocale): string;
  formatEventTime(date: Date, timezone: string, locale: CalendarLocale): string;
}

export interface RecurringScopePrompter {
  requestScope(event: CalendarEvent, mode: RecurringPromptMode): Promise<RecurringEditScope | null>;
}

/**
 * CHECK: HTTP methods, paths, response schemas, and hook-delegated calls (`fetchEvents`,
 * `handleRefresh`, `toggleCalendar`, `handleDuplicateEvent`, `handleDeleteEvent`, `handleQuickAdd`)
 * are NOT SHOWN in contract §11.
 */
export interface CalendarTransport {
  searchCalendarEvents(accountId: string, query: string): Promise<unknown>;
  createCalendarEvent(input: CreateCalendarEventInput): Promise<unknown>;
  updateCalendarEvent(input: UpdateCalendarEventInput): Promise<unknown>;
  deleteCalendarEvent(input: DeleteCalendarEventInput): Promise<unknown>;
  exportCalendarIcs(accountId: string, calendarIds: readonly string[] | undefined, start: string, end: string): Promise<unknown>;
  fetchEvents(accountId: string): Promise<unknown>;
  refresh(accountId: string): Promise<void>;
  loadPreferences(): Promise<Partial<CalendarPreferences>>;
  toggleCalendar(calendar: CalendarInfo): Promise<void>;
  quickAdd?(accountId: string, text: string): Promise<unknown>;
}

export interface CalendarEffects {
  toast(kind: ToastKind, key: string, fallback?: ToastFallback): void;
  openExternal(url: string): Promise<void>;
  exportIcsFile(filename: string, content: string): Promise<void>;
  onSelectEvent?(event: CalendarEvent): void;
  onCreateEvent?(): void;
  onEditEvent?(event: CalendarEvent): void;
  onReauthorize?(): void;
}

/**
 * CHECK: Retry counts, backoff delays, and request timeouts are NOT SHOWN in contract §13.
 * Search debounce (200ms) and tooltip delay (300ms) come from §13; queue retry values are defaults.
 */
export interface CalendarTimingConfig {
  readonly searchDebounceMs: number;
  readonly tooltipDelayMs: number;
  readonly queueRetryBaseMs: number;
  readonly queueRetryMaxMs: number;
  readonly queueMaxAttempts: number;
}
