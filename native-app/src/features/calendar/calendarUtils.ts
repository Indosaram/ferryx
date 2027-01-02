import type {
  AttendeeCounts,
  CalendarAccount,
  CalendarCategory,
  CalendarDisplayEvent,
  CalendarEvent,
  CalendarEventColors,
  CalendarThemePalette,
  CalendarTimezoneAdapter,
  CalendarViewMode,
  NavigationAction,
  RecurringScope,
  UpdateCalendarEventInput,
  WeekStartDay,
} from "./types";

export const DEFAULT_EVENT_COLOR = "#3b82f6";
export const HARDCODED_TIMEZONES: readonly string[] = [
  "UTC",
  "America/New_York",
  "Europe/London",
  "Asia/Tokyo",
  "Asia/Seoul",
];

export const DEFAULT_PALETTE: CalendarThemePalette = {
  background: "#ffffff",
  surface: "#f8fafc",
  raised: "#ffffff",
  control: "#e2e8f0",
  border: "#cbd5e1",
  inputBorder: "#94a3b8",
  primary: "#2563eb",
  onPrimary: "#ffffff",
  text: "#0f172a",
  textSecondary: "#475569",
  textTertiary: "#94a3b8",
  danger: "#dc2626",
  workingContainer: "#dbeafe",
  onWorkingContainer: "#1e3a8a",
  workingBorder: "#3b82f6",
  warningContainer: "#fef3c7",
  onWarningContainer: "#92400e",
  warningBorder: "#f59e0b",
  nonWorkHourFill: "rgba(0, 0, 0, 0.035)",
};

export function tr(language: "en" | "ko", en: string, ko: string): string {
  return language === "ko" ? ko : en;
}

export function normalizeWeekStart(raw: number | string | null | undefined): WeekStartDay {
  const num = Number(raw);
  if (num === 1 || num === 6) return num;
  return 0;
}

/**
 * CHECK: Fixes Defect #1 — on mobile (`isMobile === true`), non-agenda views render Day view,
 * so Prev/Next navigation and toolbar labels must treat it as `"day"` rather than `"month"` or `"year"`.
 */
export function resolveEffectiveView(view: CalendarViewMode, isMobile: boolean): CalendarViewMode {
  if (isMobile) {
    return view === "agenda" ? "agenda" : "day";
  }
  return view;
}

export function resolveEffectiveAccountId(
  accountId: string | undefined,
  accounts: readonly CalendarAccount[],
): string {
  if (accountId) return accountId;
  const gmail = accounts.find((acc) => acc.auth_type === "oauth2_gmail" || acc.provider === "gmail");
  return gmail?.id ?? "";
}

export function getLocalTimezone(): string {
  try {
    return Intl.DateTimeFormat().resolvedOptions().timeZone || "UTC";
  } catch {
    return "UTC";
  }
}

/**
 * Fixes Defect #11 — deduplicates the local timezone if it is already in the 5 hardcoded zones.
 */
export function getTimezoneOptions(localTimezone: string = getLocalTimezone()): readonly string[] {
  const seen = new Set<string>();
  const options: string[] = [];
  for (const tz of [localTimezone, ...HARDCODED_TIMEZONES]) {
    if (tz && !seen.has(tz)) {
      seen.add(tz);
      options.push(tz);
    }
  }
  return options;
}

export function parseAllDayDate(dateStr: string): Date {
  const parts = dateStr.split("-").map(Number);
  const y = parts[0] ?? 1970;
  const m = parts[1] ?? 1;
  const d = parts[2] ?? 1;
  return new Date(y, m - 1, d);
}

export function formatAllDayDate(date: Date): string {
  const y = date.getFullYear();
  const m = String(date.getMonth() + 1).padStart(2, "0");
  const d = String(date.getDate()).padStart(2, "0");
  return `${y}-${m}-${d}`;
}

export function addDays(date: Date, delta: number): Date {
  const next = new Date(date.getTime());
  next.setDate(next.getDate() + delta);
  return next;
}

export function addMonths(date: Date, delta: number): Date {
  const next = new Date(date.getTime());
  const originalDay = next.getDate();
  next.setDate(1);
  next.setMonth(next.getMonth() + delta);
  const daysInMonth = new Date(next.getFullYear(), next.getMonth() + 1, 0).getDate();
  next.setDate(Math.min(originalDay, daysInMonth));
  return next;
}

export function startOfWeek(date: Date, weekStartsOn: WeekStartDay): Date {
  const next = new Date(date.getFullYear(), date.getMonth(), date.getDate());
  const diff = (next.getDay() - weekStartsOn + 7) % 7;
  next.setDate(next.getDate() - diff);
  return next;
}

export function endOfWeek(date: Date, weekStartsOn: WeekStartDay): Date {
  return addDays(startOfWeek(date, weekStartsOn), 6);
}

export function navigateDate(
  current: Date,
  action: NavigationAction,
  effectiveView: CalendarViewMode,
  now: () => Date = () => new Date(),
): Date {
  if (action === "TODAY") {
    return now();
  }
  const dir = action === "PREV" ? -1 : 1;
  switch (effectiveView) {
    case "month":
    case "agenda":
      return addMonths(current, dir);
    case "week":
      return addDays(current, dir * 7);
    case "day":
      return addDays(current, dir);
    case "year": {
      const next = new Date(current.getTime());
      next.setFullYear(next.getFullYear() + dir);
      return next;
    }
  }
}

export function formatToolbarLabel(
  date: Date,
  effectiveView: CalendarViewMode,
  weekStartsOn: WeekStartDay,
  language: "en" | "ko",
): string {
  const locale = language === "ko" ? "ko-KR" : "en-US";
  switch (effectiveView) {
    case "month":
    case "agenda":
      return new Intl.DateTimeFormat(locale, { month: "long", year: "numeric" }).format(date);
    case "week": {
      const start = startOfWeek(date, weekStartsOn);
      const end = endOfWeek(date, weekStartsOn);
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

export function roundTo15Minutes(date: Date): Date {
  const next = new Date(date.getTime());
  const roundedMinutes = Math.round(next.getMinutes() / 15) * 15;
  next.setMinutes(roundedMinutes, 0, 0);
  return next;
}

export function isRecurringEvent(event: CalendarEvent): boolean {
  return Boolean(event.recurrence_rule || event.recurring_event_id);
}

export function isReadOnlyEvent(
  event: CalendarEvent,
  readOnlyCalendarIds: ReadonlySet<string>,
): boolean {
  return Boolean(event.google_calendar_id && readOnlyCalendarIds.has(event.google_calendar_id));
}

/**
 * Fixes Defect #6 — filters out read-only events before bulk delete or move.
 */
export function filterWritableEvents(
  events: readonly CalendarEvent[],
  readOnlyCalendarIds: ReadonlySet<string>,
): readonly CalendarEvent[] {
  return events.filter((ev) => !isReadOnlyEvent(ev, readOnlyCalendarIds));
}

export function toDisplayEvent(
  event: CalendarEvent,
  timezone: string,
  untitledLabel: string,
  timezoneAdapter?: CalendarTimezoneAdapter,
): CalendarDisplayEvent {
  let start: Date;
  let end: Date;

  if (event.all_day) {
    start = parseAllDayDate(event.dtstart);
    end = event.dtend ? parseAllDayDate(event.dtend) : addDays(start, 1);
  } else {
    const rawStart = new Date(event.dtstart);
    const rawEnd = event.dtend ? new Date(event.dtend) : rawStart;
    const localTz = timezoneAdapter?.localTimezone ?? getLocalTimezone();
    if (timezone === localTz || !timezoneAdapter) {
      start = rawStart;
      end = rawEnd;
    } else {
      start = timezoneAdapter.toZonedTime(rawStart, timezone);
      end = event.dtend ? timezoneAdapter.toZonedTime(rawEnd, timezone) : start;
    }
  }

  return {
    id: event.id,
    title: event.summary?.trim() ? event.summary : untitledLabel,
    start,
    end,
    allDay: event.all_day,
    resource: event,
  };
}

export function getContrastTextColor(hexColor: string): string {
  const cleaned = hexColor.trim().replace(/^#/, "");
  if (cleaned.length !== 6 || !/^[0-9a-fA-F]{6}$/.test(cleaned)) {
    return "#ffffff";
  }
  const r = parseInt(cleaned.slice(0, 2), 16);
  const g = parseInt(cleaned.slice(2, 4), 16);
  const b = parseInt(cleaned.slice(4, 6), 16);
  const luminance = (0.299 * r + 0.587 * g + 0.114 * b) / 255;
  return luminance > 0.6 ? "#1f2937" : "#ffffff";
}

export function resolveEventColors(
  event: CalendarEvent,
  categoryColorMap: ReadonlyMap<string, string>,
  palette: CalendarThemePalette,
): CalendarEventColors {
  if (event.event_type === "focusTime") {
    return {
      backgroundColor: palette.workingContainer,
      textColor: palette.onWorkingContainer,
      borderColor: palette.workingBorder,
    };
  }
  if (event.event_type === "outOfOffice") {
    return {
      backgroundColor: palette.warningContainer,
      textColor: palette.onWarningContainer,
      borderColor: palette.warningBorder,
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

const attendeeCache = new WeakMap<CalendarEvent, AttendeeCounts | null>();

export function parseAttendeeCounts(event: CalendarEvent): AttendeeCounts | null {
  if (attendeeCache.has(event)) {
    return attendeeCache.get(event) ?? null;
  }
  if (!event.attendees_json) {
    attendeeCache.set(event, null);
    return null;
  }
  try {
    const parsed: unknown = JSON.parse(event.attendees_json);
    if (!Array.isArray(parsed) || parsed.length === 0) {
      attendeeCache.set(event, null);
      return null;
    }
    let accepted = 0;
    let declined = 0;
    let pending = 0;
    for (const entry of parsed) {
      if (typeof entry !== "object" || entry === null) {
        pending += 1;
        continue;
      }
      const record = entry as Record<string, unknown>;
      const status =
        typeof record.responseStatus === "string"
          ? record.responseStatus
          : typeof record.response_status === "string"
            ? record.response_status
            : "";
      if (status === "accepted") accepted += 1;
      else if (status === "declined") declined += 1;
      else pending += 1;
    }
    const result: AttendeeCounts = { accepted, declined, pending, total: parsed.length };
    attendeeCache.set(event, result);
    return result;
  } catch {
    attendeeCache.set(event, null);
    return null;
  }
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

export function truncateDescription(description: string | undefined, maxLength: number = 200): string | undefined {
  if (!description) return undefined;
  if (description.length <= maxLength) return description;
  return `${description.slice(0, maxLength)}...`;
}

/**
 * Fixes Defect #12 — parses both hours and minutes (e.g. "09:30") instead of ignoring minutes.
 */
export function isWithinWorkingHours(
  date: Date,
  workingHoursStart: string = "09:00",
  workingHoursEnd: string = "18:00",
): boolean {
  const parseMinutes = (value: string, fallbackHour: number): number => {
    const [hStr, mStr] = value.split(":");
    const h = Number(hStr);
    const m = Number(mStr ?? "0");
    if (!Number.isFinite(h) || !Number.isFinite(m)) return fallbackHour * 60;
    return h * 60 + m;
  };
  const startMin = parseMinutes(workingHoursStart, 9);
  const endMin = parseMinutes(workingHoursEnd, 18);
  const currentMin = date.getHours() * 60 + date.getMinutes();
  return currentMin >= startMin && currentMin < endMin;
}

const BASE64_ALPHABET = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

function encodeUtf8Base64NoPad(input: string): string {
  const bytes: number[] = [];
  for (let i = 0; i < input.length; i += 1) {
    let codePoint = input.charCodeAt(i);
    if (codePoint >= 0xd800 && codePoint <= 0xdbff && i + 1 < input.length) {
      const next = input.charCodeAt(i + 1);
      if (next >= 0xdc00 && next <= 0xdfff) {
        codePoint = ((codePoint - 0xd800) << 10) + (next - 0xdc00) + 0x10000;
        i += 1;
      }
    }
    if (codePoint < 0x80) {
      bytes.push(codePoint);
    } else if (codePoint < 0x800) {
      bytes.push(0xc0 | (codePoint >> 6), 0x80 | (codePoint & 0x3f));
    } else if (codePoint < 0x10000) {
      bytes.push(
        0xe0 | (codePoint >> 12),
        0x80 | ((codePoint >> 6) & 0x3f),
        0x80 | (codePoint & 0x3f),
      );
    } else {
      bytes.push(
        0xf0 | (codePoint >> 18),
        0x80 | ((codePoint >> 12) & 0x3f),
        0x80 | ((codePoint >> 6) & 0x3f),
        0x80 | (codePoint & 0x3f),
      );
    }
  }

  let output = "";
  for (let i = 0; i < bytes.length; i += 3) {
    const b0 = bytes[i] ?? 0;
    const b1 = bytes[i + 1];
    const b2 = bytes[i + 2];
    output += BASE64_ALPHABET[b0 >> 2];
    output += BASE64_ALPHABET[((b0 & 3) << 4) | ((b1 ?? 0) >> 4)];
    if (b1 !== undefined) {
      output += BASE64_ALPHABET[((b1 & 15) << 2) | ((b2 ?? 0) >> 6)];
    }
    if (b2 !== undefined) {
      output += BASE64_ALPHABET[b2 & 63];
    }
  }
  return output;
}

/**
 * Fixes Defect #15 — encodes UTF-8 safely instead of calling `btoa`, which throws on non-Latin1 characters.
 */
export function buildGoogleCalendarUrl(event: CalendarEvent): string {
  if (!event.uid) {
    return "https://calendar.google.com/calendar/r/event";
  }
  const calendarId = event.google_calendar_id ?? "";
  const encoded = encodeUtf8Base64NoPad(`${event.uid} ${calendarId}`);
  return `https://calendar.google.com/calendar/event?eid=${encoded}`;
}

/**
 * Fixes Defect #7 — preserves event fields when moving an event to another calendar.
 */
export function buildMoveCalendarPayload(
  event: CalendarEvent,
  targetCalendarId: string,
  selectedTimezone: string,
  editScope?: RecurringScope,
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

/**
 * Fixes Defects #4 & #5 — keeps YYYY-MM-DD for all-day resizes/drops and converts non-local
 * zoned wall-clock dates back to UTC via `fromZonedTime` before serializing ISO timestamps.
 */
export function buildRescheduledEventPayload(
  event: CalendarEvent,
  start: Date,
  end: Date,
  isAllDay: boolean,
  selectedTimezone: string,
  editScope?: RecurringScope,
  timezoneAdapter?: CalendarTimezoneAdapter,
): UpdateCalendarEventInput {
  if (isAllDay) {
    return {
      event_id: event.id,
      summary: event.summary,
      description: event.description,
      location: event.location,
      dtstart: formatAllDayDate(start),
      dtend: formatAllDayDate(end),
      all_day: true,
      edit_scope: editScope,
    };
  }

  const roundedStart = roundTo15Minutes(start);
  const roundedEnd = roundTo15Minutes(end);
  const localTz = timezoneAdapter?.localTimezone ?? getLocalTimezone();
  const utcStart =
    timezoneAdapter && selectedTimezone !== localTz
      ? timezoneAdapter.fromZonedTime(roundedStart, selectedTimezone)
      : roundedStart;
  const utcEnd =
    timezoneAdapter && selectedTimezone !== localTz
      ? timezoneAdapter.fromZonedTime(roundedEnd, selectedTimezone)
      : roundedEnd;

  return {
    event_id: event.id,
    summary: event.summary,
    description: event.description,
    location: event.location,
    dtstart: utcStart.toISOString(),
    dtend: utcEnd.toISOString(),
    all_day: false,
    time_zone: selectedTimezone,
    edit_scope: editScope,
  };
}

/**
 * Fixes Defect #8 — extracts individual `BEGIN:VEVENT`..`END:VEVENT` blocks safely instead of
 * greedily slicing from first `BEGIN:VEVENT` to `lastIndexOf("END:VEVENT")`.
 */
export function extractVEvents(icsText: string, matchUid?: string): readonly string[] {
  const blocks: string[] = [];
  const regex = /BEGIN:VEVENT[\s\S]*?END:VEVENT/g;
  let match = regex.exec(icsText);
  while (match !== null) {
    blocks.push(match[0]);
    match = regex.exec(icsText);
  }
  if (!matchUid) return blocks;
  const matched = blocks.filter((block) => block.includes(`UID:${matchUid}`));
  return matched.length > 0 ? matched : blocks;
}

export function combineIcsEvents(veventBlocks: readonly string[]): string {
  return [
    "BEGIN:VCALENDAR",
    "VERSION:2.0",
    "PRODID:-//Ferryx//Mail Calendar//EN",
    ...veventBlocks,
    "END:VCALENDAR",
  ].join("\r\n");
}

export function filterEventsForView(
  events: readonly CalendarDisplayEvent[],
  anchorDate: Date,
  effectiveView: CalendarViewMode,
  weekStartsOn: WeekStartDay,
  hideWeekends: boolean,
): readonly CalendarDisplayEvent[] {
  const dayStart = new Date(anchorDate.getFullYear(), anchorDate.getMonth(), anchorDate.getDate());
  let rangeStart: Date;
  let rangeEnd: Date;

  switch (effectiveView) {
    case "day":
      rangeStart = dayStart;
      rangeEnd = addDays(dayStart, 1);
      break;
    case "week":
      rangeStart = startOfWeek(dayStart, weekStartsOn);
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
    const overlaps = ev.start < rangeEnd && ev.end >= rangeStart;
    if (!overlaps) return false;
    if (hideWeekends && (effectiveView === "week" || effectiveView === "month")) {
      const dow = ev.start.getDay();
      if (dow === 0 || dow === 6) return false;
    }
    return true;
  });
}
