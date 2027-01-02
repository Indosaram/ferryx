import { parseAllDayDate } from "../../../../../ui/src/mail/app/utils/calendarDate";
import type * as Wire from "../data/wire";
import { readZoneParts, zonedToIso } from "./form";
import { calendarWords as say } from "./words";

export type WeekStart = 0 | 1 | 6;
export type CalendarView = "month" | "day" | "agenda" | "year";
export type AgendaGroup = "today" | "upcoming" | "past";

export type DayCell = {
  date: Date;
  key: string;
  inMonth: boolean;
  isToday: boolean;
};

export type DayHour = {
  offsetMinutes: number;
  hour: number;
  label: string;
  ms: number;
};

export type DayTimeline = {
  startMs: number;
  endMs: number;
  totalMinutes: number;
  hours: DayHour[];
};

export type TimedEventLayout = {
  event: Wire.CalendarEvent;
  startMinute: number;
  endMinute: number;
  lane: number;
  lanes: number;
  continuesBefore: boolean;
  continuesAfter: boolean;
};

export type DayEvents = {
  allDay: Wire.CalendarEvent[];
  timed: TimedEventLayout[];
};

export type TimeZoneChoice = { id: string; label: string };

const MINUTE_MS = 60_000;
const HOUR_MS = 3_600_000;

const pad2 = (n: number) => (n < 10 ? `0${n}` : String(n));

export function parseWeekStart(raw: string | null | undefined): WeekStart {
  if (raw === "1") return 1;
  if (raw === "6") return 6;
  return 0;
}

export function dayKey(date: Date): string {
  return `${date.getFullYear()}-${pad2(date.getMonth() + 1)}-${pad2(date.getDate())}`;
}

export function parseDayKey(key: string): Date {
  return parseAllDayDate(key);
}

export function addDays(date: Date, delta: number): Date {
  return new Date(date.getFullYear(), date.getMonth(), date.getDate() + delta);
}

export function addMonths(date: Date, delta: number): Date {
  const year = date.getFullYear();
  const month = date.getMonth() + delta;
  const lastDay = new Date(year, month + 1, 0).getDate();
  return new Date(year, month, Math.min(date.getDate(), lastDay));
}

export function isSameDay(a: Date, b: Date): boolean {
  return a.getFullYear() === b.getFullYear() && a.getMonth() === b.getMonth() && a.getDate() === b.getDate();
}

export function startOfWeek(date: Date, weekStartsOn: WeekStart): Date {
  const offset = (date.getDay() - weekStartsOn + 7) % 7;
  return addDays(date, -offset);
}

export function weekdayIndices(weekStartsOn: WeekStart, hideWeekends = false): number[] {
  const order: number[] = [];
  for (let i = 0; i < 7; i++) {
    const day = (weekStartsOn + i) % 7;
    if (hideWeekends && (day === 0 || day === 6)) continue;
    order.push(day);
  }
  return order;
}

/** Full weeks covering the given month (month is 0-indexed). */
export function monthGrid(year: number, month: number, weekStartsOn: WeekStart, today: Date, hideWeekends = false): DayCell[][] {
  const first = new Date(year, month, 1);
  const last = new Date(year, month + 1, 0);
  const start = startOfWeek(first, weekStartsOn);
  const end = addDays(startOfWeek(last, weekStartsOn), 6);
  const todayKey = dayKey(today);
  const weeks: DayCell[][] = [];
  let cursor = start;
  while (cursor <= end) {
    const week: DayCell[] = [];
    for (let i = 0; i < 7; i++) {
      const dow = cursor.getDay();
      if (!hideWeekends || (dow !== 0 && dow !== 6)) {
        const key = dayKey(cursor);
        week.push({ date: cursor, key, inMonth: cursor.getMonth() === month, isToday: key === todayKey });
      }
      cursor = addDays(cursor, 1);
    }
    weeks.push(week);
  }
  return weeks;
}

/** When a day begins in the given time zone, also where the clocks skip midnight. */
function midnightMs(day: Date, timeZone: string): number {
  return Date.parse(zonedToIso(`${dayKey(day)}T00:00`, timeZone) ?? "");
}

export function zonedDayKey(ms: number, timeZone: string): string {
  const p = readZoneParts(ms, timeZone);
  return `${p.year}-${pad2(p.month)}-${pad2(p.day)}`;
}

/**
 * Hour slots for a calendar day in `timeZone`.
 * Produces 23 hours on spring-forward DST days, 25 on fall-back DST days, and 24 otherwise.
 */
export function dayTimeline(date: Date, timeZone: string): DayTimeline {
  const startMs = midnightMs(date, timeZone);
  const endMs = midnightMs(addDays(date, 1), timeZone);
  const totalMinutes = Math.max(60, Math.round((endMs - startMs) / MINUTE_MS));
  const hours: DayHour[] = [];
  for (let offsetMinutes = 0; offsetMinutes < totalMinutes; offsetMinutes += 60) {
    const ms = startMs + offsetMinutes * MINUTE_MS;
    const hour = readZoneParts(ms, timeZone).hour;
    hours.push({ offsetMinutes, hour, label: `${pad2(hour)}:00`, ms });
  }
  return { startMs, endMs, totalMinutes, hours };
}

function allDayRange(event: Wire.CalendarEvent): { startKey: string; lastKey: string } | null {
  if (!event.dtstart) return null;
  const start = parseAllDayDate(event.dtstart.slice(0, 10));
  if (Number.isNaN(start.getTime())) return null;
  let last = start;
  if (event.dtend) {
    const end = parseAllDayDate(event.dtend.slice(0, 10));
    if (!Number.isNaN(end.getTime()) && end > start) {
      // All-day dtend is exclusive.
      last = addDays(end, -1);
    }
  }
  return { startKey: dayKey(start), lastKey: dayKey(last) };
}

function timedBounds(event: Wire.CalendarEvent): { startMs: number; endMs: number } | null {
  if (!event.dtstart) return null;
  const startMs = Date.parse(event.dtstart);
  if (Number.isNaN(startMs)) return null;
  const parsedEnd = event.dtend ? Date.parse(event.dtend) : Number.NaN;
  const endMs = !Number.isNaN(parsedEnd) && parsedEnd > startMs ? parsedEnd : startMs + HOUR_MS;
  return { startMs, endMs };
}

type RawSlot = Omit<TimedEventLayout, "lane" | "lanes">;

/** Assigns collision-free side-by-side lanes to timed events on a day. */
export function assignLanes(slots: readonly RawSlot[]): TimedEventLayout[] {
  if (slots.length === 0) return [];
  const sorted = [...slots].sort(
    (a, b) => a.startMinute - b.startMinute || b.endMinute - a.endMinute || a.event.id.localeCompare(b.event.id),
  );
  const result: TimedEventLayout[] = [];
  let cluster: RawSlot[] = [];
  let clusterEnd = -1;

  const flush = () => {
    if (cluster.length === 0) return;
    const laneEnds: number[] = [];
    const placed: { slot: RawSlot; lane: number }[] = [];
    for (const slot of cluster) {
      let chosen = -1;
      for (let i = 0; i < laneEnds.length; i++) {
        if ((laneEnds[i] ?? Infinity) <= slot.startMinute) {
          chosen = i;
          break;
        }
      }
      if (chosen === -1) {
        chosen = laneEnds.length;
        laneEnds.push(slot.endMinute);
      } else {
        laneEnds[chosen] = slot.endMinute;
      }
      placed.push({ slot, lane: chosen });
    }
    const lanes = laneEnds.length;
    for (const { slot, lane } of placed) {
      result.push({ ...slot, lane, lanes });
    }
    cluster = [];
  };

  for (const slot of sorted) {
    if (cluster.length > 0 && slot.startMinute >= clusterEnd) {
      flush();
    }
    cluster.push(slot);
    if (slot.endMinute > clusterEnd) clusterEnd = slot.endMinute;
  }
  flush();
  return result;
}

/** Splits a day's events into all-day events and lane-assigned timed events (including multi-day and cross-midnight). */
export function eventsForDay(events: readonly Wire.CalendarEvent[], date: Date, timeZone: string): DayEvents {
  const targetKey = dayKey(date);
  const { startMs: dayStartMs, endMs: dayEndMs } = dayTimeline(date, timeZone);
  const allDay: Wire.CalendarEvent[] = [];
  const rawTimed: RawSlot[] = [];

  for (const event of events) {
    if (event.all_day) {
      const range = allDayRange(event);
      if (range && targetKey >= range.startKey && targetKey <= range.lastKey) {
        allDay.push(event);
      }
      continue;
    }
    const bounds = timedBounds(event);
    if (!bounds) continue;
    if (bounds.startMs < dayEndMs && bounds.endMs > dayStartMs) {
      const clampedStart = Math.max(bounds.startMs, dayStartMs);
      const clampedEnd = Math.min(bounds.endMs, dayEndMs);
      rawTimed.push({
        event,
        startMinute: (clampedStart - dayStartMs) / MINUTE_MS,
        endMinute: (clampedEnd - dayStartMs) / MINUTE_MS,
        continuesBefore: bounds.startMs < dayStartMs,
        continuesAfter: bounds.endMs > dayEndMs,
      });
    }
  }

  allDay.sort((a, b) => a.summary.localeCompare(b.summary) || a.id.localeCompare(b.id));
  return { allDay, timed: assignLanes(rawTimed) };
}

/** Set of YYYY-MM-DD keys that contain at least one event (including multi-day spans). */
export function eventDayKeys(events: readonly Wire.CalendarEvent[], timeZone: string): Set<string> {
  const keys = new Set<string>();
  for (const event of events) {
    if (event.all_day) {
      const range = allDayRange(event);
      if (!range) continue;
      let cursor = parseDayKey(range.startKey);
      const last = parseDayKey(range.lastKey);
      for (let guard = 0; cursor <= last && guard < 366; guard++) {
        keys.add(dayKey(cursor));
        cursor = addDays(cursor, 1);
      }
      continue;
    }
    const bounds = timedBounds(event);
    if (!bounds) continue;
    const startKey = zonedDayKey(bounds.startMs, timeZone);
    // Subtract 1 ms so an event ending exactly at midnight does not mark the next day.
    const endKey = zonedDayKey(Math.max(bounds.startMs, bounds.endMs - 1), timeZone);
    let cursor = parseDayKey(startKey);
    const last = parseDayKey(endKey);
    for (let guard = 0; cursor <= last && guard < 366; guard++) {
      keys.add(dayKey(cursor));
      cursor = addDays(cursor, 1);
    }
  }
  return keys;
}

export function timeZoneLabel(timeZone: string, at: Date = new Date()): string {
  const city = timeZone === "UTC" ? "UTC" : (timeZone.split("/").pop() ?? timeZone).replace(/_/g, " ");
  try {
    const parts = new Intl.DateTimeFormat("en-US", { timeZone, timeZoneName: "short" }).formatToParts(at);
    const short = parts.find((p) => p.type === "timeZoneName")?.value;
    if (short && short !== city) return `${city} (${short})`;
  } catch {
    return city;
  }
  return city;
}

export function timeZoneChoices(localZone: string): TimeZoneChoice[] {
  const fixed: TimeZoneChoice[] = [
    { id: localZone, label: `${say.zones.local} (${timeZoneLabel(localZone)})` },
    { id: "UTC", label: say.zones.utc },
    { id: "America/New_York", label: say.zones.newYork },
    { id: "Europe/London", label: say.zones.london },
    { id: "Asia/Tokyo", label: say.zones.tokyo },
    { id: "Asia/Seoul", label: say.zones.seoul },
  ];
  const seen = new Set<string>();
  return fixed.filter((item) => {
    if (seen.has(item.id)) return false;
    seen.add(item.id);
    return true;
  });
}

export function formatEventTime(event: Wire.CalendarEvent, timeZone: string, includeDate = false): string {
  if (event.all_day) {
    const range = allDayRange(event);
    if (!range) return say.allDay;
    const start = parseDayKey(range.startKey);
    const startText = formatShortDate(start);
    if (range.lastKey > range.startKey) {
      return `${startText} - ${formatShortDate(parseDayKey(range.lastKey))}`;
    }
    return includeDate ? `${startText}, ${say.allDay}` : say.allDay;
  }
  const startMs = Date.parse(event.dtstart);
  if (Number.isNaN(startMs)) return "";
  const startParts = readZoneParts(startMs, timeZone);
  const startClock = `${pad2(startParts.hour)}:${pad2(startParts.minute)}`;
  const startDay = `${startParts.year}-${pad2(startParts.month)}-${pad2(startParts.day)}`;
  const startDateText = formatShortDate(parseDayKey(startDay));

  if (!event.dtend) {
    return includeDate ? `${startDateText}, ${startClock}` : startClock;
  }
  const endMs = Date.parse(event.dtend);
  if (Number.isNaN(endMs)) {
    return includeDate ? `${startDateText}, ${startClock}` : startClock;
  }
  const endParts = readZoneParts(endMs, timeZone);
  const endClock = `${pad2(endParts.hour)}:${pad2(endParts.minute)}`;
  const endDay = `${endParts.year}-${pad2(endParts.month)}-${pad2(endParts.day)}`;
  if (endDay === startDay) {
    return includeDate ? `${startDateText}, ${startClock} - ${endClock}` : `${startClock} - ${endClock}`;
  }
  return `${startDateText} ${startClock} - ${formatShortDate(parseDayKey(endDay))} ${endClock}`;
}

export function formatShortDate(date: Date): string {
  const dow = say.weekdaysShort[date.getDay()] ?? "";
  const mon = say.monthsShort[date.getMonth()] ?? "";
  return `${dow}, ${mon} ${date.getDate()}`;
}

export function formatPeriodTitle(date: Date, view: CalendarView): string {
  if (view === "year") return String(date.getFullYear());
  if (view === "day") return `${formatShortDate(date)}, ${date.getFullYear()}`;
  return `${say.months[date.getMonth()] ?? ""} ${date.getFullYear()}`;
}

export function agendaGroupOf(event: Wire.CalendarEvent, today: Date, timeZone: string): AgendaGroup {
  const todayStr = dayKey(today);
  if (event.all_day) {
    const range = allDayRange(event);
    if (!range) return "past";
    if (todayStr >= range.startKey && todayStr <= range.lastKey) return "today";
    return range.startKey > todayStr ? "upcoming" : "past";
  }
  const bounds = timedBounds(event);
  if (!bounds) return "past";
  const { startMs, endMs } = dayTimeline(today, timeZone);
  if (bounds.startMs < endMs && bounds.endMs > startMs) return "today";
  return bounds.startMs >= endMs ? "upcoming" : "past";
}

export function sortEventsByStart(events: readonly Wire.CalendarEvent[]): Wire.CalendarEvent[] {
  return [...events].sort((a, b) => {
    const ta = a.all_day ? parseAllDayDate(a.dtstart.slice(0, 10)).getTime() : Date.parse(a.dtstart);
    const tb = b.all_day ? parseAllDayDate(b.dtstart.slice(0, 10)).getTime() : Date.parse(b.dtstart);
    const sa = Number.isNaN(ta) ? 0 : ta;
    const sb = Number.isNaN(tb) ? 0 : tb;
    return sa - sb || a.id.localeCompare(b.id);
  });
}

export function eventColor(
  event: Wire.CalendarEvent,
  categories: readonly Wire.CalendarCategory[],
  fallback: string,
): string {
  if (event.category) {
    const match = categories.find((c) => c.name.toLowerCase() === event.category?.toLowerCase());
    if (match?.color) return match.color;
  }
  return event.color || event.calendar_color || fallback;
}

export function parseWorkingHour(raw: string | null | undefined, fallback: number): number {
  if (!raw) return fallback;
  const hour = Number(raw.split(":")[0]);
  return Number.isFinite(hour) && hour >= 0 && hour <= 23 ? hour : fallback;
}

// Lightweight change bus so CalendarsSheet can tell CalendarScreen to reload even when a formSheet closes without blurring it.
const calendarChangeListeners = new Set<() => void>();

export function notifyCalendarChange(): void {
  for (const listener of [...calendarChangeListeners]) listener();
}

export function subscribeCalendarChange(listener: () => void): () => void {
  calendarChangeListeners.add(listener);
  return () => {
    calendarChangeListeners.delete(listener);
  };
}
