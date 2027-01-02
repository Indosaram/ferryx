import { MailError } from "../mail/data/errors";
import type { AttendeeSummary, CalendarEvent, CalendarInfo, CalendarPreferences, WeekStart } from "./types";

const GOOGLE_CALENDAR_FALLBACK_URL = "https://calendar.google.com/calendar/r/event";
const DEFAULT_DESCRIPTION_LIMIT = 200;

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === "object" && value !== null && !Array.isArray(value);

const optionalString = (value: unknown): string | undefined =>
  typeof value === "string" && value.length > 0 ? value : undefined;

const optionalNumber = (value: unknown): number | undefined =>
  typeof value === "number" && Number.isFinite(value) ? value : undefined;

/**
 * Normalizes week start to 1 (Mon) or 6 (Sat), else 0 (Sun) (contract §3, §12).
 */
export function parseWeekStart(raw: unknown): WeekStart {
  const num = typeof raw === "number" ? raw : typeof raw === "string" && raw.trim() !== "" ? Number(raw) : NaN;
  if (num === 1 || num === 6) return num;
  return 0;
}

/**
 * Parses `HH:MM` or `H` working-hour strings into minutes from midnight.
 * Fixes Defect #12: preserves minutes (e.g. "09:30" -> 570) instead of discarding them.
 */
export function parseWorkingHourMinutes(value: string | undefined, fallbackHour: number): number {
  const fallback = fallbackHour * 60;
  if (!value || !value.trim()) return fallback;
  const parts = value.trim().split(":");
  const hour = Number(parts[0]);
  const minute = parts.length > 1 ? Number(parts[1]) : 0;
  if (!Number.isInteger(hour) || hour < 0 || hour > 24) return fallback;
  if (!Number.isInteger(minute) || minute < 0 || minute > 59) return fallback;
  if (hour === 24 && minute > 0) return fallback;
  return hour * 60 + minute;
}

/**
 * Parses `YYYY-MM-DD` into a local Date (year, month - 1, day).
 * Returns null if the string is not a valid calendar date.
 */
export function parseAllDayDate(dateStr: string): Date | null {
  const match = /^(\d{4})-(\d{2})-(\d{2})$/.exec(dateStr.trim());
  if (!match) return null;
  const y = Number(match[1]);
  const m = Number(match[2]);
  const d = Number(match[3]);
  const date = new Date(y, m - 1, d);
  if (date.getFullYear() !== y || date.getMonth() !== m - 1 || date.getDate() !== d) {
    return null;
  }
  return date;
}

export function formatAllDayDate(date: Date): string {
  const y = String(date.getFullYear()).padStart(4, "0");
  const m = String(date.getMonth() + 1).padStart(2, "0");
  const d = String(date.getDate()).padStart(2, "0");
  return `${y}-${m}-${d}`;
}

/**
 * Validates and normalizes a single server `CalendarEvent` object.
 * Returns null if required fields (`id`, `account_id`, `dtstart`) are missing or invalid.
 */
export function parseCalendarEvent(raw: unknown): CalendarEvent | null {
  if (!isRecord(raw)) return null;
  if (typeof raw.id !== "string" || raw.id.length === 0) return null;
  if (typeof raw.account_id !== "string") return null;
  if (typeof raw.dtstart !== "string" || raw.dtstart.length === 0) return null;

  const allDay = raw.all_day === true;
  if (allDay) {
    if (!parseAllDayDate(raw.dtstart)) return null;
  } else if (Number.isNaN(new Date(raw.dtstart).getTime())) {
    return null;
  }

  const dtend = optionalString(raw.dtend);
  if (dtend !== undefined) {
    if (allDay && !parseAllDayDate(dtend)) return null;
    if (!allDay && Number.isNaN(new Date(dtend).getTime())) return null;
  }

  return {
    id: raw.id,
    account_id: raw.account_id,
    summary: typeof raw.summary === "string" ? raw.summary : "",
    description: typeof raw.description === "string" ? raw.description : undefined,
    dtstart: raw.dtstart,
    dtend,
    location: optionalString(raw.location),
    all_day: allDay,
    color: optionalString(raw.color),
    calendar_color: optionalString(raw.calendar_color),
    google_calendar_id: optionalString(raw.google_calendar_id),
    category: optionalString(raw.category),
    event_type: optionalString(raw.event_type),
    recurrence_rule: optionalString(raw.recurrence_rule),
    recurring_event_id: optionalString(raw.recurring_event_id),
    hangout_link: optionalString(raw.hangout_link),
    attendees_json: optionalString(raw.attendees_json),
    uid: optionalString(raw.uid),
    travel_time_minutes: optionalNumber(raw.travel_time_minutes),
    time_zone: optionalString(raw.time_zone),
  };
}

/**
 * Validates a server array response of calendar events, preserving server order (contract §14).
 * Throws `MailError("CALENDAR_INVALID_RESPONSE", ...)` if the top-level payload is not an array.
 */
export function parseCalendarEventsResponse(raw: unknown): {
  readonly events: readonly CalendarEvent[];
  readonly droppedCount: number;
} {
  if (!Array.isArray(raw)) {
    throw new MailError("CALENDAR_INVALID_RESPONSE", "Expected an array of calendar events");
  }
  const events: CalendarEvent[] = [];
  let droppedCount = 0;
  for (const item of raw) {
    const parsed = parseCalendarEvent(item);
    if (parsed) {
      events.push(parsed);
    } else {
      droppedCount += 1;
    }
  }
  return { events, droppedCount };
}

export function parseCalendarInfo(raw: unknown): CalendarInfo | null {
  if (!isRecord(raw)) return null;
  if (typeof raw.id !== "string" || raw.id.length === 0) return null;
  if (typeof raw.account_id !== "string") return null;
  return {
    id: raw.id,
    account_id: raw.account_id,
    google_calendar_id: optionalString(raw.google_calendar_id),
    summary: typeof raw.summary === "string" ? raw.summary : "",
    color: optionalString(raw.color),
    read_only: raw.read_only === true,
    active: raw.active !== false,
  };
}

export function parsePreferencesPatch(raw: unknown): Partial<CalendarPreferences> {
  if (!isRecord(raw)) return {};
  const patch: {
    weekStart?: WeekStart;
    hideWeekends?: boolean;
    selectedTimezone?: string;
    workingHoursStart?: string;
    workingHoursEnd?: string;
  } = {};
  if ("weekStart" in raw) patch.weekStart = parseWeekStart(raw.weekStart);
  if (typeof raw.hideWeekends === "boolean") patch.hideWeekends = raw.hideWeekends;
  if (typeof raw.selectedTimezone === "string" && raw.selectedTimezone.length > 0) {
    patch.selectedTimezone = raw.selectedTimezone;
  }
  if (typeof raw.workingHoursStart === "string") patch.workingHoursStart = raw.workingHoursStart;
  if (typeof raw.workingHoursEnd === "string") patch.workingHoursEnd = raw.workingHoursEnd;
  return patch;
}

/**
 * Parses `attendees_json` with optional WeakMap caching per event object (contract §4).
 * Counts `responseStatus || response_status`: "accepted", "declined", else pending.
 */
export function parseAttendeesJson(
  attendeesJson: string | undefined,
  cache?: WeakMap<CalendarEvent, AttendeeSummary>,
  eventRef?: CalendarEvent,
): AttendeeSummary | null {
  if (!attendeesJson) return null;
  if (cache && eventRef) {
    const cached = cache.get(eventRef);
    if (cached) return cached;
  }
  let parsed: unknown;
  try {
    parsed = JSON.parse(attendeesJson);
  } catch {
    return null;
  }
  if (!Array.isArray(parsed)) return null;

  let accepted = 0;
  let declined = 0;
  let pending = 0;
  let total = 0;
  for (const item of parsed) {
    if (!isRecord(item)) continue;
    total += 1;
    const status =
      typeof item.responseStatus === "string"
        ? item.responseStatus
        : typeof item.response_status === "string"
          ? item.response_status
          : "";
    if (status === "accepted") accepted += 1;
    else if (status === "declined") declined += 1;
    else pending += 1;
  }

  const summary: AttendeeSummary = { total, accepted, declined, pending };
  if (cache && eventRef) {
    cache.set(eventRef, summary);
  }
  return summary;
}

/**
 * Validates an ICS string response from `exportCalendarIcs`.
 */
export function parseIcsResponse(raw: unknown): string {
  if (typeof raw !== "string") {
    throw new MailError("CALENDAR_INVALID_RESPONSE", "Expected ICS string response");
  }
  return raw;
}

/**
 * Extracts individual `BEGIN:VEVENT`..`END:VEVENT` blocks instead of greedy `indexOf`/`lastIndexOf`.
 * Fixes Defect #8: avoids capturing unrelated events when multiple VEVENTs exist in the export.
 * If `expectedUid` is provided, filters to blocks whose `UID:` line matches `expectedUid`
 * (falling back to all blocks only if none carries a `UID:` line).
 */
export function extractVEvents(icsText: string, expectedUid?: string): readonly string[] {
  const normalized = icsText.replace(/\r\n/g, "\n").replace(/\r/g, "\n");
  const blocks: string[] = [];
  const startMarker = "BEGIN:VEVENT";
  const endMarker = "END:VEVENT";

  let cursor = 0;
  while (cursor < normalized.length) {
    const startIdx = normalized.indexOf(startMarker, cursor);
    if (startIdx === -1) break;
    const endIdx = normalized.indexOf(endMarker, startIdx + startMarker.length);
    if (endIdx === -1) break;
    const block = normalized.slice(startIdx, endIdx + endMarker.length).replace(/\n/g, "\r\n");
    blocks.push(block);
    cursor = endIdx + endMarker.length;
  }

  if (!expectedUid || blocks.length <= 1) return blocks;

  const matched = blocks.filter((block) => {
    const lines = block.split("\r\n");
    return lines.some((line) => line.startsWith("UID:") && line.slice(4).trim() === expectedUid);
  });
  return matched.length > 0 ? matched : blocks;
}

/**
 * Wraps extracted VEVENT blocks in a VCALENDAR envelope joined with `\r\n` (contract §5).
 */
export function buildCombinedIcs(vevents: readonly string[]): string {
  return [
    "BEGIN:VCALENDAR",
    "VERSION:2.0",
    "PRODID:-//Ferryx//Mail Calendar//EN",
    ...vevents,
    "END:VCALENDAR",
  ].join("\r\n");
}

const BASE64_CHARS = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/**
 * Pure UTF-8 -> Base64 encoder (no `btoa` Latin-1 restriction; works in all JS/Hermes runtimes).
 * Fixes Defect #15: handles non-Latin1 Unicode characters in event/calendar IDs.
 */
export function encodeUtf8Base64(input: string): string {
  const bytes = new TextEncoder().encode(input);
  let output = "";
  for (let i = 0; i < bytes.length; i += 3) {
    const b0 = bytes[i] ?? 0;
    const hasB1 = i + 1 < bytes.length;
    const hasB2 = i + 2 < bytes.length;
    const b1 = hasB1 ? (bytes[i + 1] ?? 0) : 0;
    const b2 = hasB2 ? (bytes[i + 2] ?? 0) : 0;

    const triple = (b0 << 16) | (b1 << 8) | b2;
    output += BASE64_CHARS[(triple >> 18) & 0x3f] ?? "";
    output += BASE64_CHARS[(triple >> 12) & 0x3f] ?? "";
    output += hasB1 ? (BASE64_CHARS[(triple >> 6) & 0x3f] ?? "") : "=";
    output += hasB2 ? (BASE64_CHARS[triple & 0x3f] ?? "") : "=";
  }
  return output;
}

/**
 * Builds the Google Calendar event deep link (contract §5).
 * Fixes Defect #15 by using UTF-8-safe base64 encoding.
 *
 * CHECK: Contract §5 shows `btoa(`${externalId} ${calendarId}`).replace(/=/g, "")` but does not
 * show how `externalId` is derived from `resource.uid` (e.g. whether `@google.com` is stripped).
 */
export function buildGoogleCalendarUrl(uid: string | undefined, calendarId: string | undefined): string {
  if (!uid) return GOOGLE_CALENDAR_FALLBACK_URL;
  const externalId = uid.trim();
  const calId = (calendarId ?? "").trim();
  if (!externalId || !calId) return GOOGLE_CALENDAR_FALLBACK_URL;
  const encoded = encodeUtf8Base64(`${externalId} ${calId}`).replace(/=/g, "");
  return `https://calendar.google.com/calendar/event?eid=${encodeURIComponent(encoded)}`;
}

export function truncateDescription(
  description: string | undefined,
  limit = DEFAULT_DESCRIPTION_LIMIT,
): string | undefined {
  if (description === undefined || description.length === 0) return undefined;
  if (description.length <= limit) return description;
  return `${description.slice(0, limit)}...`;
}
