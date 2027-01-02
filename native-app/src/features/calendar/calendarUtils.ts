import type { ReactElement } from "react";

import type { Palette } from "../../ui/theme/palette";
import {
  DEFAULT_EVENT_COLOR,
  endOfWeekLocal,
  getContrastTextColor,
  getTimezoneOptions as getTimezoneOptionsFromLogic,
  HARDCODED_TIMEZONES,
  isEventReadOnly,
  isEventRecurring,
  isNonWorkingSlot,
  navigateDate as navigateDateFromLogic,
  resolveEffectiveAccountId as resolveEffectiveAccountIdFromLogic,
  resolveEffectiveView,
  roundTo15Minutes,
  startOfWeekLocal,
  toNormalizedEvent,
  toServerTimestamps,
} from "./logic";
import {
  buildCombinedIcs,
  buildGoogleCalendarUrl as buildGoogleCalendarUrlFromParts,
  extractVEvents,
  formatAllDayDate,
  parseAllDayDate as parseAllDayDateNullable,
  parseAttendeesJson,
  parseWeekStart,
  truncateDescription,
} from "./parsing";
import type {
  AttendeeSummary,
  CalendarAccount,
  CalendarCategory,
  CalendarEvent,
  CalendarView,
  NavigateAction,
  NormalizedCalendarEvent,
  RecurringEditScope,
  TimezoneConverter,
  UpdateCalendarEventInput,
  WeekStart,
} from "./types";

export {
  DEFAULT_EVENT_COLOR,
  extractVEvents,
  formatAllDayDate,
  getContrastTextColor,
  HARDCODED_TIMEZONES,
  isEventReadOnly as isReadOnlyEvent,
  isEventRecurring as isRecurringEvent,
  parseWeekStart as normalizeWeekStart,
  resolveEffectiveView,
  roundTo15Minutes,
  truncateDescription,
};

export interface CalendarEventColors {
  readonly backgroundColor: string;
  readonly textColor: string;
  readonly borderColor: string;
}

/**
 * Sub-views whose internals are injected by the host navigator/screen.
 */
export interface CalendarExternalViews {
  readonly renderMiniCalendar?: (props: {
    value: Date;
    onChange: (date: Date) => void;
    events: readonly CalendarEvent[];
    weekStartsOn: WeekStart;
  }) => ReactElement | null;
  readonly renderYearView?: (props: {
    date: Date;
    events: readonly CalendarEvent[];
    onSelectDate: (date: Date) => void;
    onSelectEvent: (event: CalendarEvent) => void;
  }) => ReactElement | null;
  readonly renderMobileDayView?: (props: {
    date: Date;
    events: readonly NormalizedCalendarEvent[];
    workingHoursStart: string;
    workingHoursEnd: string;
    onSelectEvent: (event: CalendarEvent) => void;
  }) => ReactElement | null;
  readonly renderTodayPanel?: (props: {
    events: readonly CalendarEvent[];
    onNavigateDate: (date: Date) => void;
  }) => ReactElement | null;
}

export function tr(language: "en" | "ko", en: string, ko: string): string {
  return language === "ko" ? ko : en;
}

export function resolveEffectiveAccountId(
  accountId: string | undefined,
  accounts: readonly CalendarAccount[],
): string {
  return resolveEffectiveAccountIdFromLogic(accountId ?? "", accounts);
}

export function getLocalTimezone(): string {
  try {
    return Intl.DateTimeFormat().resolvedOptions().timeZone || "UTC";
  } catch {
    return "UTC";
  }
}

const fallbackTimezoneConverter: TimezoneConverter = {
  localTimezone: getLocalTimezone,
  toZonedTime: (date) => new Date(date.getTime()),
  fromZonedTime: (date) => new Date(date.getTime()),
};

export function getTimezoneOptions(localTimezone: string = getLocalTimezone()): readonly string[] {
  return getTimezoneOptionsFromLogic(localTimezone);
}

export function parseAllDayDate(dateStr: string): Date {
  const parsed = parseAllDayDateNullable(dateStr);
  if (parsed) return parsed;
  const fallback = new Date(dateStr);
  return Number.isNaN(fallback.getTime()) ? new Date(1970, 0, 1) : fallback;
}

export function addDays(date: Date, delta: number): Date {
  const next = new Date(date.getTime());
  next.setDate(next.getDate() + delta);
  return next;
}

export function startOfWeek(date: Date, weekStartsOn: WeekStart): Date {
  return startOfWeekLocal(date, weekStartsOn);
}

export function endOfWeek(date: Date, weekStartsOn: WeekStart): Date {
  return endOfWeekLocal(date, weekStartsOn);
}

export function navigateDate(
  current: Date,
  action: NavigateAction,
  effectiveView: CalendarView,
  now: () => Date = () => new Date(),
): Date {
  return navigateDateFromLogic(current, action, effectiveView, false, now());
}

export function formatToolbarLabel(
  date: Date,
  effectiveView: CalendarView,
  weekStartsOn: WeekStart,
  language: "en" | "ko",
): string {
  const locale = language === "ko" ? "ko-KR" : "en-US";
  switch (effectiveView) {
    case "month":
    case "agenda":
      return new Intl.DateTimeFormat(locale, { month: "long", year: "numeric" }).format(date);
    case "week": {
      const start = startOfWeekLocal(date, weekStartsOn);
      const end = endOfWeekLocal(date, weekStartsOn);
      const startStr = new Intl.DateTimeFormat(locale, { month: "short", day: "numeric" }).format(start);
      const endStr = new Intl.DateTimeFormat(locale, {
        month: "short",
        day: "numeric",
        year: "numeric",
      }).format(end);
      return `${startStr} - ${endStr}`;
    }
    case "day":
      return new Intl.DateTimeFormat(locale, {
        month: "long",
        day: "numeric",
        year: "numeric",
      }).format(date);
    case "year":
      return new Intl.DateTimeFormat(locale, { year: "numeric" }).format(date);
  }
}

export function filterWritableEvents(
  events: readonly CalendarEvent[],
  readOnlyCalendarIds: ReadonlySet<string>,
): readonly CalendarEvent[] {
  return events.filter((ev) => !isEventReadOnly(ev, readOnlyCalendarIds));
}

export function toDisplayEvent(
  event: CalendarEvent,
  timezone: string,
  untitledLabel: string,
  timezoneConverter?: TimezoneConverter,
): NormalizedCalendarEvent {
  return toNormalizedEvent(event, timezone, timezoneConverter ?? fallbackTimezoneConverter, untitledLabel);
}

export function resolveEventColors(
  event: CalendarEvent,
  categoryColorMap: ReadonlyMap<string, string>,
  colors: Palette,
): CalendarEventColors {
  if (event.event_type === "focusTime") {
    return {
      backgroundColor: colors.working,
      textColor: getContrastTextColor(colors.working),
      borderColor: colors.working,
    };
  }
  if (event.event_type === "outOfOffice") {
    return {
      backgroundColor: colors.warning,
      textColor: getContrastTextColor(colors.warning),
      borderColor: colors.warning,
    };
  }

  let bg = event.color || event.calendar_color || DEFAULT_EVENT_COLOR;
  if (event.category) {
    const mapped = categoryColorMap.get(event.category.toLowerCase());
    if (mapped) bg = mapped;
  }

  return {
    backgroundColor: bg,
    textColor: getContrastTextColor(bg),
    borderColor: bg,
  };
}

export function buildCategoryColorMap(
  categories: readonly CalendarCategory[],
): ReadonlyMap<string, string> {
  const map = new Map<string, string>();
  for (const cat of categories) {
    map.set(cat.name.toLowerCase(), cat.color);
  }
  return map;
}

const attendeeCache = new WeakMap<CalendarEvent, AttendeeSummary>();

export function parseAttendeeCounts(event: CalendarEvent): AttendeeSummary | null {
  const summary = parseAttendeesJson(event.attendees_json, attendeeCache, event);
  return summary && summary.total > 0 ? summary : null;
}

export function formatEventRange(
  event: CalendarEvent,
  timeZone: string,
  language: "en" | "ko",
): string {
  const locale = language === "ko" ? "ko-KR" : "en-US";
  if (event.all_day) {
    const start = parseAllDayDate(event.dtstart);
    const lastDay = event.dtend ? addDays(parseAllDayDate(event.dtend), -1) : start;
    const fmt = new Intl.DateTimeFormat(locale, { month: "short", day: "numeric" });
    if (formatAllDayDate(lastDay) <= formatAllDayDate(start)) {
      return fmt.format(start);
    }
    return `${fmt.format(start)} – ${fmt.format(lastDay)}`;
  }

  const start = new Date(event.dtstart);
  const end = event.dtend ? new Date(event.dtend) : start;
  const dayFmt = new Intl.DateTimeFormat(locale, {
    timeZone,
    month: "short",
    day: "numeric",
  });
  const timeFmt = new Intl.DateTimeFormat(locale, {
    timeZone,
    hour: "numeric",
    minute: "2-digit",
  });

  const startDay = dayFmt.format(start);
  const endDay = dayFmt.format(end);
  const startLabel = `${startDay} ${timeFmt.format(start)}`;
  return startDay === endDay
    ? `${startLabel} – ${timeFmt.format(end)}`
    : `${startLabel} – ${endDay} ${timeFmt.format(end)}`;
}

export function isWithinWorkingHours(
  date: Date,
  workingHoursStart: string = "09:00",
  workingHoursEnd: string = "18:00",
): boolean {
  return !isNonWorkingSlot(date, workingHoursStart, workingHoursEnd);
}

export function buildGoogleCalendarUrl(event: CalendarEvent): string {
  return buildGoogleCalendarUrlFromParts(event.uid, event.google_calendar_id);
}

export function buildMoveCalendarPayload(
  event: CalendarEvent,
  targetCalendarId: string,
  selectedTimezone: string,
  editScope?: RecurringEditScope,
): UpdateCalendarEventInput {
  return {
    event_id: event.id,
    summary: event.summary,
    description: event.description,
    location: event.location,
    dtstart: event.dtstart,
    dtend: event.dtend,
    all_day: event.all_day,
    time_zone: event.all_day ? undefined : (event.time_zone ?? selectedTimezone),
    edit_scope: editScope,
    target_calendar_id: targetCalendarId,
  };
}

export function buildRescheduledEventPayload(
  event: CalendarEvent,
  start: Date,
  end: Date,
  isAllDay: boolean,
  selectedTimezone: string,
  editScope?: RecurringEditScope,
  timezoneConverter?: TimezoneConverter,
): UpdateCalendarEventInput {
  const timestamps = toServerTimestamps(
    start,
    end,
    isAllDay,
    selectedTimezone,
    timezoneConverter ?? fallbackTimezoneConverter,
  );
  return {
    event_id: event.id,
    summary: event.summary,
    description: event.description,
    location: event.location,
    dtstart: timestamps.dtstart,
    dtend: timestamps.dtend,
    all_day: isAllDay,
    time_zone: timestamps.time_zone,
    edit_scope: editScope,
  };
}

export function combineIcsEvents(veventBlocks: readonly string[]): string {
  return buildCombinedIcs(veventBlocks);
}

export function filterEventsForView(
  events: readonly NormalizedCalendarEvent[],
  anchorDate: Date,
  effectiveView: CalendarView,
  weekStartsOn: WeekStart,
  hideWeekends: boolean,
): readonly NormalizedCalendarEvent[] {
  const dayStart = new Date(anchorDate.getFullYear(), anchorDate.getMonth(), anchorDate.getDate());
  let rangeStart: Date;
  let rangeEnd: Date;

  switch (effectiveView) {
    case "day":
      rangeStart = dayStart;
      rangeEnd = addDays(dayStart, 1);
      break;
    case "week":
      rangeStart = startOfWeekLocal(dayStart, weekStartsOn);
      rangeEnd = addDays(rangeStart, 7);
      break;
    case "year":
      rangeStart = new Date(dayStart.getFullYear(), 0, 1);
      rangeEnd = new Date(dayStart.getFullYear() + 1, 0, 1);
      break;
    case "month":
    case "agenda":
      rangeStart = new Date(dayStart.getFullYear(), dayStart.getMonth(), 1);
      rangeEnd = new Date(dayStart.getFullYear(), dayStart.getMonth() + 1, 1);
      break;
  }

  return events.filter((ev) => {
    const overlaps =
      ev.start < rangeEnd &&
      (ev.end > rangeStart || (ev.end.getTime() === ev.start.getTime() && ev.start >= rangeStart));
    if (!overlaps) return false;
    if (hideWeekends && (effectiveView === "week" || effectiveView === "month")) {
      const dow = ev.start.getDay();
      if (dow === 0 || dow === 6) return false;
    }
    return true;
  });
}
