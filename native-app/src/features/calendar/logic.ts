import {
  formatAllDayDate,
  parseAllDayDate,
  parseAttendeesJson,
  parseWorkingHourMinutes,
} from "./parsing";
import type {
  AttendeeSummary,
  CalendarAccount,
  CalendarCategory,
  CalendarDateFormatter,
  CalendarEvent,
  CalendarInfo,
  CalendarLocale,
  CalendarRenderer,
  CalendarState,
  CalendarView,
  EventColorStyle,
  EventStyleDescriptor,
  MobileCalendarView,
  NavigateAction,
  NormalizedCalendarEvent,
  SidebarAccountGroup,
  TimezoneConverter,
  WeekStart,
} from "./types";

export const MOBILE_BREAKPOINT_PX = 640;
export const SIDEBAR_BREAKPOINT_PX = 1024;
export const DEFAULT_EVENT_COLOR = "#3b82f6";
export const HARDCODED_TIMEZONES = [
  "UTC",
  "America/New_York",
  "Europe/London",
  "Asia/Tokyo",
  "Asia/Seoul",
] as const;

export function computeIsMobile(paneWidth: number | null, windowWidth: number): boolean {
  const width = paneWidth !== null ? paneWidth : windowWidth;
  return width < MOBILE_BREAKPOINT_PX;
}

export function computeSidebarVisible(paneWidth: number | null, windowWidth: number): boolean {
  const width = paneWidth !== null ? paneWidth : windowWidth;
  return width >= SIDEBAR_BREAKPOINT_PX;
}

/**
 * Fixes Defect #1: On mobile, any view other than `"agenda"` renders `<MobileDayView>`,
 * so navigation and view logic must treat it as `"day"` rather than `"month"` or `"year"`.
 */
export function resolveEffectiveView(view: CalendarView, isMobile: boolean): CalendarView {
  if (isMobile && view !== "agenda") return "day";
  return view;
}

export function resolveRenderer(view: CalendarView, isMobile: boolean): CalendarRenderer {
  if (view === "year" && !isMobile) return "year";
  if (isMobile && view !== "agenda") return "mobileDay";
  return "grid";
}

export function isMobileSwitcherActive(currentView: CalendarView, buttonView: MobileCalendarView): boolean {
  return currentView === buttonView || (buttonView === "day" && currentView !== "agenda");
}

export function gridRemountKey(weekStart: WeekStart, hideWeekends: boolean): string {
  return `${weekStart}-${String(hideWeekends)}`;
}

function addDaysLocal(date: Date, deltaDays: number): Date {
  const next = new Date(date.getTime());
  next.setDate(next.getDate() + deltaDays);
  return next;
}

function addMonthsLocal(date: Date, deltaMonths: number): Date {
  const targetYear = date.getFullYear();
  const targetMonth = date.getMonth() + deltaMonths;
  const day = date.getDate();
  const firstOfTarget = new Date(targetYear, targetMonth, 1, date.getHours(), date.getMinutes(), date.getSeconds(), date.getMilliseconds());
  const daysInTargetMonth = new Date(firstOfTarget.getFullYear(), firstOfTarget.getMonth() + 1, 0).getDate();
  firstOfTarget.setDate(Math.min(day, daysInTargetMonth));
  return firstOfTarget;
}

function addYearsLocal(date: Date, deltaYears: number): Date {
  return addMonthsLocal(date, deltaYears * 12);
}

export function startOfWeekLocal(date: Date, weekStartsOn: WeekStart): Date {
  const day = date.getDay();
  const diff = (day - weekStartsOn + 7) % 7;
  const start = new Date(date.getFullYear(), date.getMonth(), date.getDate() - diff);
  return start;
}

export function endOfWeekLocal(date: Date, weekStartsOn: WeekStart): Date {
  const start = startOfWeekLocal(date, weekStartsOn);
  return addDaysLocal(start, 6);
}

/**
 * Computes next date for `"TODAY"` | `"PREV"` | `"NEXT"`.
 * Fixes Defect #1: uses `resolveEffectiveView(view, isMobile)` so mobile day view steps by 1 day.
 */
export function navigateDate(
  current: Date,
  action: NavigateAction,
  view: CalendarView,
  isMobile: boolean,
  now: Date,
): Date {
  if (action === "TODAY") return new Date(now.getTime());
  const delta = action === "PREV" ? -1 : 1;
  const effectiveView = resolveEffectiveView(view, isMobile);
  switch (effectiveView) {
    case "month":
    case "agenda":
      return addMonthsLocal(current, delta);
    case "week":
      return addDaysLocal(current, delta * 7);
    case "day":
      return addDaysLocal(current, delta);
    case "year":
      return addYearsLocal(current, delta);
  }
}

/**
 * Computes toolbar header label.
 * Fixes Defect #3: accepts `weekStartsOn` directly so label updates whenever `weekStart` changes.
 */
export function getToolbarLabel(
  date: Date,
  view: CalendarView,
  isMobile: boolean,
  weekStartsOn: WeekStart,
  locale: CalendarLocale,
  formatter: CalendarDateFormatter,
): string {
  const effectiveView = resolveEffectiveView(view, isMobile);
  switch (effectiveView) {
    case "month":
    case "agenda":
      return formatter.formatMonthYear(date, locale);
    case "week": {
      const start = startOfWeekLocal(date, weekStartsOn);
      const end = endOfWeekLocal(date, weekStartsOn);
      return formatter.formatWeekRange(start, end, locale);
    }
    case "day":
      return formatter.formatDayFull(date, locale);
    case "year":
      return formatter.formatYear(date, locale);
  }
}

/**
 * Rounds a Date to the nearest 15-minute increment with seconds and milliseconds zeroed (contract §6, §13).
 */
export function roundTo15Minutes(date: Date): Date {
  const next = new Date(date.getTime());
  const roundedMinutes = Math.round(next.getMinutes() / 15) * 15;
  next.setMinutes(roundedMinutes, 0, 0);
  return next;
}

/**
 * Checks whether a timeslot falls outside working hours.
 * Fixes Defect #12: compares total minutes from midnight (`hour * 60 + minute`), not just hours.
 */
export function isNonWorkingSlot(
  date: Date,
  workingHoursStart: string | undefined,
  workingHoursEnd: string | undefined,
): boolean {
  const startMinutes = parseWorkingHourMinutes(workingHoursStart, 9);
  const endMinutes = parseWorkingHourMinutes(workingHoursEnd, 18);
  const slotMinutes = date.getHours() * 60 + date.getMinutes();
  return slotMinutes < startMinutes || slotMinutes >= endMinutes;
}

/**
 * Converts a server `CalendarEvent` into a normalized display event (contract §4 `toRbcEvent`).
 */
export function toNormalizedEvent(
  event: CalendarEvent,
  selectedTimezone: string,
  tz: TimezoneConverter,
  untitledLabel: string,
): NormalizedCalendarEvent {
  const title = event.summary || untitledLabel;
  if (event.all_day) {
    const start = parseAllDayDate(event.dtstart) ?? new Date(event.dtstart);
    const end = event.dtend
      ? (parseAllDayDate(event.dtend) ?? addDaysLocal(start, 1))
      : addDaysLocal(start, 1);
    return { id: event.id, title, start, end, allDay: true, resource: event };
  }

  const rawStart = new Date(event.dtstart);
  const rawEnd = event.dtend ? new Date(event.dtend) : new Date(rawStart.getTime());
  const localTz = tz.localTimezone();
  if (selectedTimezone === localTz) {
    return { id: event.id, title, start: rawStart, end: rawEnd, allDay: false, resource: event };
  }
  const start = tz.toZonedTime(rawStart, selectedTimezone);
  const end = event.dtend ? tz.toZonedTime(rawEnd, selectedTimezone) : new Date(start.getTime());
  return { id: event.id, title, start, end, allDay: false, resource: event };
}

/**
 * Converts display/grid start & end Dates back to server payload timestamps for drop/resize.
 * Fixes Defect #4 (all-day resize must send `YYYY-MM-DD`, not ISO timestamps) and
 * Defect #5 (non-local timezone wall-clock dates must be converted back via `fromZonedTime` before `.toISOString()`).
 */
export function toServerTimestamps(
  start: Date,
  end: Date,
  allDay: boolean,
  selectedTimezone: string,
  tz: TimezoneConverter,
): { readonly dtstart: string; readonly dtend: string; readonly time_zone?: string } {
  if (allDay) {
    return {
      dtstart: formatAllDayDate(start),
      dtend: formatAllDayDate(end),
    };
  }
  const roundedStart = roundTo15Minutes(start);
  const roundedEnd = roundTo15Minutes(end);
  const localTz = tz.localTimezone();
  const utcStart = selectedTimezone === localTz ? roundedStart : tz.fromZonedTime(roundedStart, selectedTimezone);
  const utcEnd = selectedTimezone === localTz ? roundedEnd : tz.fromZonedTime(roundedEnd, selectedTimezone);
  return {
    dtstart: utcStart.toISOString(),
    dtend: utcEnd.toISOString(),
    time_zone: selectedTimezone,
  };
}

/**
 * Formats an event's date/time range for tooltips and search results (contract §4 `formatEventRange`).
 *
 * CHECK: For all-day events, contract treats `dtend` as exclusive (`subDays(parseAllDayDate(dtend), 1)`).
 * Guarded so that if `dtend` equals or precedes `dtstart`, we treat it as a single-day event.
 */
export function formatEventRange(
  event: CalendarEvent,
  selectedTimezone: string,
  locale: CalendarLocale,
  formatter: CalendarDateFormatter,
): string {
  if (event.all_day) {
    const start = parseAllDayDate(event.dtstart) ?? new Date(event.dtstart);
    const parsedEnd = event.dtend ? parseAllDayDate(event.dtend) : null;
    const rawLastDay = parsedEnd ? addDaysLocal(parsedEnd, -1) : start;
    const lastDay = rawLastDay.getTime() < start.getTime() ? start : rawLastDay;
    const startDay = formatter.formatEventDay(start, selectedTimezone, locale);
    const endDay = formatter.formatEventDay(lastDay, selectedTimezone, locale);
    return startDay === endDay ? startDay : `${startDay} – ${endDay}`;
  }

  const start = new Date(event.dtstart);
  const end = event.dtend ? new Date(event.dtend) : start;
  const startDay = formatter.formatEventDay(start, selectedTimezone, locale);
  const startTime = formatter.formatEventTime(start, selectedTimezone, locale);
  const endDay = formatter.formatEventDay(end, selectedTimezone, locale);
  const endTime = formatter.formatEventTime(end, selectedTimezone, locale);
  const startLabel = `${startDay} ${startTime}`;
  return endDay === startDay ? `${startLabel} – ${endTime}` : `${startLabel} – ${endDay} ${endTime}`;
}

/**
 * Computes WCAG-style contrast text color for a hex background (contract §4).
 * Non-6-char hex returns `"#fff"`.
 */
export function getContrastTextColor(hex: string): "#1f2937" | "#ffffff" | "#fff" {
  const clean = hex.startsWith("#") ? hex.slice(1) : hex;
  if (!/^[0-9a-fA-F]{6}$/.test(clean)) return "#fff";
  const r = parseInt(clean.slice(0, 2), 16);
  const g = parseInt(clean.slice(2, 4), 16);
  const b = parseInt(clean.slice(4, 6), 16);
  const luminance = (0.299 * r + 0.587 * g + 0.114 * b) / 255;
  return luminance > 0.6 ? "#1f2937" : "#ffffff";
}

export function isEventReadOnly(
  event: CalendarEvent,
  readOnlyCalendarIds: ReadonlySet<string>,
): boolean {
  return event.google_calendar_id ? readOnlyCalendarIds.has(event.google_calendar_id) : false;
}

export function isEventRecurring(event: CalendarEvent): boolean {
  return Boolean(event.recurrence_rule || event.recurring_event_id);
}

export function buildReadOnlyCalendarIdSet(calendars: readonly CalendarInfo[]): ReadonlySet<string> {
  const set = new Set<string>();
  for (const cal of calendars) {
    if (!cal.read_only) continue;
    set.add(cal.id);
    if (cal.google_calendar_id) set.add(cal.google_calendar_id);
  }
  return set;
}

export function getEventStyle(
  event: CalendarEvent,
  options: {
    readonly categories: readonly CalendarCategory[];
    readonly selectedEventIds: ReadonlySet<string>;
    readonly readOnlyCalendarIds: ReadonlySet<string>;
    readonly attendeeCache?: WeakMap<CalendarEvent, AttendeeSummary>;
  },
): EventStyleDescriptor {
  let color: EventColorStyle;
  let badge: "ooo" | "focus" | null = null;

  if (event.event_type === "focusTime") {
    color = { kind: "token", token: "status-working" };
    badge = "focus";
  } else if (event.event_type === "outOfOffice") {
    color = { kind: "token", token: "status-warning" };
    badge = "ooo";
  } else {
    let bg = event.color || event.calendar_color || DEFAULT_EVENT_COLOR;
    if (event.category) {
      const target = event.category.toLowerCase();
      const matched = options.categories.find((c) => c.name.toLowerCase() === target);
      if (matched) bg = matched.color;
    }
    color = { kind: "hex", backgroundColor: bg, textColor: getContrastTextColor(bg) };
  }

  return {
    color,
    isSelected: options.selectedEventIds.has(event.id),
    isReadOnly: isEventReadOnly(event, options.readOnlyCalendarIds),
    isRecurring: isEventRecurring(event),
    hasVideoLink: Boolean(event.hangout_link),
    badge,
    attendees: parseAttendeesJson(event.attendees_json, options.attendeeCache, event),
  };
}

/**
 * Resolves effective account ID: explicit `accountId`, else first Gmail account, else `""` (contract §10).
 */
export function resolveEffectiveAccountId(
  accountId: string,
  accounts: readonly CalendarAccount[],
): string {
  if (accountId) return accountId;
  const gmail = accounts.find((acc) => acc.auth_type === "oauth2_gmail" || acc.provider === "gmail");
  return gmail?.id ?? "";
}

/**
 * Returns deduplicated timezone options with the local timezone first.
 * Fixes Defect #11: avoids duplicate `<option>` when local timezone is one of the 5 hardcoded zones.
 */
export function getTimezoneOptions(localTimezone: string): readonly string[] {
  const seen = new Set<string>();
  const options: string[] = [];
  for (const tz of [localTimezone, ...HARDCODED_TIMEZONES]) {
    if (!tz || seen.has(tz)) continue;
    seen.add(tz);
    options.push(tz);
  }
  return options;
}

/**
 * Groups calendars by account in exact `accounts` and `calendars` prop order (contract §9, §14).
 * Fixes Defect #13 (renders orphan calendars even when `accounts` is empty/missing) and
 * Defect #14 (checks `effectiveAccountId` for the reauth badge instead of raw `accountId`).
 */
export function groupCalendarsByAccount(
  accounts: readonly CalendarAccount[],
  calendars: readonly CalendarInfo[],
  reauthRequired: boolean,
  effectiveAccountId: string,
): readonly SidebarAccountGroup[] {
  if (calendars.length === 0) return [];
  const accountIds = new Set(accounts.map((a) => a.id));
  const groups: SidebarAccountGroup[] = accounts.map((account) => ({
    account,
    reauthBadge: reauthRequired && account.id === effectiveAccountId,
    calendars: calendars.filter((cal) => cal.account_id === account.id),
  }));

  const unmatched = calendars.filter((cal) => !accountIds.has(cal.account_id));
  if (unmatched.length > 0) {
    groups.push({
      account: null,
      reauthBadge: false,
      calendars: unmatched,
    });
  }
  return groups;
}

/**
 * Filters selected events to writable events only, preserving `selectedEventIds` order.
 * Fixes Defect #6: blocks read-only events from bulk delete and bulk move.
 */
export function getWritableSelectedEvents(
  selectedEventIds: readonly string[],
  events: readonly CalendarEvent[],
  readOnlyCalendarIds: ReadonlySet<string>,
): { readonly writable: readonly CalendarEvent[]; readonly skippedReadOnlyCount: number } {
  const byId = new Map(events.map((e) => [e.id, e] as const));
  const writable: CalendarEvent[] = [];
  let skippedReadOnlyCount = 0;

  for (const id of selectedEventIds) {
    const ev = byId.get(id);
    if (!ev) continue;
    if (isEventReadOnly(ev, readOnlyCalendarIds)) {
      skippedReadOnlyCount += 1;
    } else {
      writable.push(ev);
    }
  }
  return { writable, skippedReadOnlyCount };
}

export interface GlobalKeyInput {
  readonly key: string;
  readonly defaultPrevented: boolean;
  readonly metaKey: boolean;
  readonly ctrlKey: boolean;
  readonly altKey: boolean;
  readonly isComposing: boolean;
  readonly isEditableTarget: boolean;
  readonly hasOpenModal: boolean;
}

export type GlobalShortcutCommand =
  | { readonly kind: "bulkDelete" }
  | { readonly kind: "deleteEvent"; readonly event: CalendarEvent }
  | { readonly kind: "duplicateEvent"; readonly eventId: string }
  | { readonly kind: "editEvent"; readonly event: CalendarEvent }
  | { readonly kind: "navigate"; readonly action: NavigateAction }
  | { readonly kind: "createEvent" }
  | { readonly kind: "setView"; readonly view: CalendarView };

/**
 * Resolves global keyboard shortcuts (contract §3, §14).
 * Ignores events when composing (Korean IME), inside editable targets, with open modals,
 * or with modifier keys. Respects read-only guards.
 */
export function resolveGlobalShortcut(
  input: GlobalKeyInput,
  state: CalendarState,
): GlobalShortcutCommand | null {
  if (
    input.defaultPrevented ||
    input.isComposing ||
    input.metaKey ||
    input.ctrlKey ||
    input.altKey ||
    input.isEditableTarget ||
    input.hasOpenModal
  ) {
    return null;
  }

  const readOnlyIds = buildReadOnlyCalendarIdSet(state.calendars);
  if (state.selectedEventIds.length > 0) {
    const lastId = state.selectedEventIds[state.selectedEventIds.length - 1];
    const lastEvent = lastId ? state.events.find((e) => e.id === lastId) : undefined;

    if (input.key === "Delete" || input.key === "Backspace") {
      if (state.selectedEventIds.length > 1) {
        return { kind: "bulkDelete" };
      }
      if (lastEvent && !isEventReadOnly(lastEvent, readOnlyIds)) {
        return { kind: "deleteEvent", event: lastEvent };
      }
      return null;
    }

    if (input.key === "c" || input.key === "C") {
      if (lastEvent && !isEventReadOnly(lastEvent, readOnlyIds)) {
        return { kind: "duplicateEvent", eventId: lastEvent.id };
      }
      return null;
    }

    if (input.key === "e" || input.key === "E") {
      if (lastEvent && !isEventReadOnly(lastEvent, readOnlyIds)) {
        return { kind: "editEvent", event: lastEvent };
      }
      return null;
    }
  }

  switch (input.key.toLowerCase()) {
    case "j":
      return { kind: "navigate", action: "NEXT" };
    case "k":
      return { kind: "navigate", action: "PREV" };
    case "t":
      return { kind: "navigate", action: "TODAY" };
    case "n":
      return { kind: "createEvent" };
    case "m":
      return { kind: "setView", view: "month" };
    case "w":
      return { kind: "setView", view: "week" };
    case "d":
      return { kind: "setView", view: "day" };
    case "a":
      return { kind: "setView", view: "agenda" };
    case "y":
      return { kind: "setView", view: "year" };
    default:
      return null;
  }
}

export interface SearchKeyInput {
  readonly key: string;
  readonly isComposing: boolean;
}

export type SearchKeyCommand =
  | { readonly kind: "moveActiveIndex"; readonly index: number }
  | { readonly kind: "openResult"; readonly event: CalendarEvent }
  | { readonly kind: "clearSearch" };

/**
 * Resolves search combobox keyboard navigation (contract §7, §14).
 * Fixes Defect #9: ignores `Enter` while IME composition (`isComposing`) is active.
 */
export function resolveSearchKeyAction(
  input: SearchKeyInput,
  search: CalendarState["search"],
): SearchKeyCommand | null {
  if (input.isComposing) return null;

  if (input.key === "ArrowDown" || input.key === "ArrowUp") {
    if (search.results.length === 0) return null;
    const step = input.key === "ArrowDown" ? 1 : -1;
    const nextIndex = (search.activeResultIndex + step + search.results.length) % search.results.length;
    return { kind: "moveActiveIndex", index: nextIndex };
  }

  if (input.key === "Enter") {
    const picked =
      (search.activeResultIndex >= 0 ? search.results[search.activeResultIndex] : undefined) ??
      (search.results.length === 1 ? search.results[0] : undefined);
    return picked ? { kind: "openResult", event: picked } : null;
  }

  if (input.key === "Escape") {
    return search.query.length > 0 ? { kind: "clearSearch" } : null;
  }

  return null;
}

export function shouldShowSearchDropdown(search: CalendarState["search"]): boolean {
  return search.focused && search.query.trim().length > 0;
}

export function isBulkContextMenu(
  eventId: string,
  selectedEventIds: readonly string[],
): boolean {
  if (selectedEventIds.length <= 1) return false;
  return selectedEventIds.includes(eventId);
}
