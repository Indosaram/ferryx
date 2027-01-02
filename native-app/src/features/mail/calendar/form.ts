import type { Wire } from "../data";
import { addressOf } from "../compose/recipients";

export type ReminderOverride = { method: "popup"; minutes: number };
export type EventType = "default" | "outOfOffice" | "focusTime";
export type EventForm = {
  summary: string;
  description: string;
  allDay: boolean;
  start: string;
  end: string;
  timeZone: string;
  location: string;
  guests: readonly string[];
  calendarId: string;
  category: string;
  travelTime: number;
  eventType: EventType;
  color: string;
  reminders: readonly ReminderOverride[];
  addMeet: boolean;
};

export type FormValidation = {
  ok: boolean;
  summary?: "required";
  start?: "required" | "invalid" | "dstGap";
  end?: "invalid" | "beforeStart" | "dstGap";
};

export type EventDiffField =
  | "summary"
  | "description"
  | "time"
  | "allDay"
  | "location"
  | "guests"
  | "calendar"
  | "category"
  | "travelTime"
  | "eventType"
  | "color"
  | "reminders"
  | "recurrence";

export type EventChange = { field: EventDiffField; before: string; after: string };

export const EVENT_COLORS = [
  { value: "", key: "default" },
  { value: "#ef4444", key: "red" },
  { value: "#f59e0b", key: "amber" },
  { value: "#10b981", key: "green" },
  { value: "#3b82f6", key: "blue" },
  { value: "#8b5cf6", key: "violet" },
] as const;

export const COMMON_ZONES = [
  "UTC",
  "America/New_York",
  "America/Los_Angeles",
  "Europe/London",
  "Europe/Paris",
  "Europe/Berlin",
  "Asia/Tokyo",
  "Asia/Seoul",
  "Asia/Shanghai",
  "Asia/Kolkata",
  "Asia/Singapore",
  "Australia/Sydney",
] as const;

const pad2 = (n: number) => String(n).padStart(2, "0");

export function deviceTimeZone(): string {
  try {
    return Intl.DateTimeFormat().resolvedOptions().timeZone || "UTC";
  } catch {
    return "UTC";
  }
}

export type LocalDate = { year: number; month: number; day: number };
export type LocalDateTime = LocalDate & { hour: number; minute: number };

export function parseDateOnly(value: string): LocalDate | null {
  const m = /^(\d{4})-(\d{2})-(\d{2})$/.exec(value.trim());
  if (!m) return null;
  const year = Number(m[1]);
  const month = Number(m[2]);
  const day = Number(m[3]);
  if (month < 1 || month > 12 || day < 1 || day > 31) return null;
  const probe = new Date(Date.UTC(year, month - 1, day));
  if (probe.getUTCFullYear() !== year || probe.getUTCMonth() !== month - 1 || probe.getUTCDate() !== day) return null;
  return { year, month, day };
}

export function parseDateTimeLocal(value: string): LocalDateTime | null {
  const m = /^(\d{4}-\d{2}-\d{2})T(\d{2}):(\d{2})$/.exec(value.trim());
  if (!m || !m[1]) return null;
  const date = parseDateOnly(m[1]);
  if (!date) return null;
  const hour = Number(m[2]);
  const minute = Number(m[3]);
  if (hour > 23 || minute > 59) return null;
  return { ...date, hour, minute };
}

export function formatDateOnly(d: LocalDate): string {
  return `${String(d.year).padStart(4, "0")}-${pad2(d.month)}-${pad2(d.day)}`;
}

export function formatDateTimeLocal(dt: LocalDateTime): string {
  return `${formatDateOnly(dt)}T${pad2(dt.hour)}:${pad2(dt.minute)}`;
}

const zoneFmtCache = new Map<string, Intl.DateTimeFormat>();

function zoneFormatter(timeZone: string): Intl.DateTimeFormat {
  let fmt = zoneFmtCache.get(timeZone);
  if (fmt) return fmt;
  if (zoneFmtCache.size >= 24) {
    const oldest = zoneFmtCache.keys().next().value;
    if (oldest !== undefined) zoneFmtCache.delete(oldest);
  }
  fmt = new Intl.DateTimeFormat("en-US", {
    timeZone,
    year: "numeric",
    month: "2-digit",
    day: "2-digit",
    weekday: "short",
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
    hourCycle: "h23",
  });
  zoneFmtCache.set(timeZone, fmt);
  return fmt;
}

export function readZoneParts(utcMs: number, timeZone: string): LocalDateTime & { second: number; weekday: string } {
  const parts = zoneFormatter(timeZone).formatToParts(utcMs);
  let year = 0;
  let month = 0;
  let day = 0;
  let hour = 0;
  let minute = 0;
  let second = 0;
  let weekday = "";
  for (const p of parts) {
    if (p.type === "year") year = Number(p.value);
    else if (p.type === "month") month = Number(p.value);
    else if (p.type === "day") day = Number(p.value);
    else if (p.type === "hour") hour = p.value === "24" ? 0 : Number(p.value);
    else if (p.type === "minute") minute = Number(p.value);
    else if (p.type === "second") second = Number(p.value);
    else if (p.type === "weekday") weekday = p.value;
  }
  return { year, month, day, hour, minute, second, weekday };
}

export function getZoneOffsetMs(utcMs: number, timeZone: string): number {
  const wholeSec = Math.floor(utcMs / 1000) * 1000;
  const p = readZoneParts(wholeSec, timeZone);
  const asUtc = Date.UTC(p.year, p.month - 1, p.day, p.hour, p.minute, p.second);
  return asUtc - wholeSec;
}

/** True when a local wall-clock time falls inside a spring-forward DST gap in `timeZone`. */
export function isDstGap(localDateTime: string, timeZone: string): boolean {
  const dt = parseDateTimeLocal(localDateTime);
  if (!dt) return false;
  const naiveUtc = Date.UTC(dt.year, dt.month - 1, dt.day, dt.hour, dt.minute, 0, 0);
  const utc1 = naiveUtc - getZoneOffsetMs(naiveUtc, timeZone);
  const utc2 = naiveUtc - getZoneOffsetMs(utc1, timeZone);
  const check = readZoneParts(utc2, timeZone);
  return (
    check.year !== dt.year ||
    check.month !== dt.month ||
    check.day !== dt.day ||
    check.hour !== dt.hour ||
    check.minute !== dt.minute
  );
}

/** Converts wall-clock `YYYY-MM-DDTHH:MM` in `timeZone` to UTC ISO; shifts forward across a DST gap. */
export function zonedToIso(localDateTime: string, timeZone: string): string | null {
  const dt = parseDateTimeLocal(localDateTime);
  if (!dt) return null;
  const naiveUtc = Date.UTC(dt.year, dt.month - 1, dt.day, dt.hour, dt.minute, 0, 0);
  const utc1 = naiveUtc - getZoneOffsetMs(naiveUtc, timeZone);
  const utc2 = naiveUtc - getZoneOffsetMs(utc1, timeZone);
  const check = readZoneParts(utc2, timeZone);
  const exact =
    check.year === dt.year &&
    check.month === dt.month &&
    check.day === dt.day &&
    check.hour === dt.hour &&
    check.minute === dt.minute;
  return new Date(exact ? utc2 : utc1).toISOString();
}

export function isoToZonedDateTime(iso: string, timeZone: string): string {
  const ms = Date.parse(iso);
  if (Number.isNaN(ms)) return "";
  const p = readZoneParts(ms, timeZone);
  return formatDateTimeLocal(p);
}

/** Extracts `YYYY-MM-DD` without shifting across time zones. */
export function isoToDateOnly(iso: string): string {
  const match = /^(\d{4}-\d{2}-\d{2})/.exec(iso.trim());
  if (match && match[1]) return match[1];
  const ms = Date.parse(iso);
  if (Number.isNaN(ms)) return "";
  const d = new Date(ms);
  return formatDateOnly({ year: d.getFullYear(), month: d.getMonth() + 1, day: d.getDate() });
}

export function addMinutesInZone(localDateTime: string, minutes: number, timeZone: string): string {
  const iso = zonedToIso(localDateTime, timeZone);
  if (!iso) return localDateTime;
  return isoToZonedDateTime(new Date(Date.parse(iso) + minutes * 60_000).toISOString(), timeZone);
}

export function addDays(date: string, days: number): string {
  const d = parseDateOnly(date);
  return d ? new Date(Date.UTC(d.year, d.month - 1, d.day + days)).toISOString().slice(0, 10) : date;
}

export function bareEmail(entry: string): string {
  const trimmed = entry.trim();
  const match = /<(.+?)>/.exec(trimmed);
  return (match && match[1] ? match[1] : trimmed).trim();
}

function parseAttendeesJson(json: string | null | undefined): string[] {
  if (!json) return [];
  try {
    const parsed: unknown = JSON.parse(json);
    if (!Array.isArray(parsed)) return [];
    const emails: string[] = [];
    for (const item of parsed) {
      if (typeof item === "object" && item !== null && "email" in item && typeof item.email === "string" && item.email.trim()) {
        emails.push(item.email.trim());
      }
    }
    return emails;
  } catch {
    return [];
  }
}

function parseRemindersJson(json: string | null | undefined): ReminderOverride[] {
  if (!json) return [];
  try {
    const parsed: unknown = JSON.parse(json);
    if (typeof parsed !== "object" || parsed === null || !("overrides" in parsed) || !Array.isArray(parsed.overrides)) return [];
    const out: ReminderOverride[] = [];
    for (const item of parsed.overrides) {
      if (typeof item === "object" && item !== null && "minutes" in item && typeof item.minutes === "number" && item.minutes > 0) {
        out.push({ method: "popup", minutes: item.minutes });
      }
    }
    return out;
  } catch {
    return [];
  }
}

function normalizeEventType(raw: string | null | undefined): EventType {
  return raw === "outOfOffice" || raw === "focusTime" ? raw : "default";
}

/** The end of an all-day event is the day after its last day, in every calendar service. */
function lastDay(start: string, dtend: string): string {
  const last = addDays(isoToDateOnly(dtend), -1);
  return last < start ? start : last;
}

export function eventToForm(event: Wire.CalendarEvent, fallbackTimeZone: string): EventForm {
  const tz = event.start_tz || fallbackTimeZone;
  const start = event.all_day ? isoToDateOnly(event.dtstart) : isoToZonedDateTime(event.dtstart, tz);
  const end = event.dtend ? (event.all_day ? lastDay(start, event.dtend) : isoToZonedDateTime(event.dtend, tz)) : "";
  return {
    summary: event.summary,
    description: event.description ?? "",
    allDay: event.all_day,
    start,
    end,
    timeZone: tz,
    location: event.location ?? "",
    guests: parseAttendeesJson(event.attendees_json),
    calendarId: event.google_calendar_id ?? "",
    category: event.category ?? "",
    travelTime: event.travel_time_minutes ?? 0,
    eventType: normalizeEventType(event.event_type),
    color: event.color ?? "",
    reminders: parseRemindersJson(event.reminders_json),
    addMeet: false,
  };
}

export function newEventForm(options: {
  start: string;
  allDay: boolean;
  timeZone: string;
  calendarId?: string;
  reminderMinutes?: number;
}): EventForm {
  const { allDay, timeZone, calendarId = "", reminderMinutes = 10 } = options;
  let start = "";
  let end = "";
  if (allDay) {
    start = parseDateOnly(options.start) ? options.start : isoToDateOnly(options.start);
    end = start;
  } else {
    start = parseDateTimeLocal(options.start) ? options.start : isoToZonedDateTime(options.start, timeZone);
    end = start ? addMinutesInZone(start, 60, timeZone) : "";
  }
  return {
    summary: "",
    description: "",
    allDay,
    start,
    end,
    timeZone,
    location: "",
    guests: [],
    calendarId,
    category: "",
    travelTime: 0,
    eventType: "default",
    color: "",
    reminders: [{ method: "popup", minutes: reminderMinutes }],
    addMeet: false,
  };
}

export function toggleAllDay(form: EventForm, nextAllDay: boolean): EventForm {
  if (nextAllDay === form.allDay) return form;
  if (nextAllDay) {
    return {
      ...form,
      allDay: true,
      start: form.start.slice(0, 10),
      end: form.end.slice(0, 10),
    };
  }
  return {
    ...form,
    allDay: false,
    start: form.start && !form.start.includes("T") ? `${form.start}T09:00` : form.start,
    end: form.end && !form.end.includes("T") ? `${form.end}T10:00` : form.end,
  };
}

export function validateEventForm(form: EventForm): FormValidation {
  const result: FormValidation = { ok: true };
  if (!form.summary.trim()) {
    result.ok = false;
    result.summary = "required";
  }
  if (!form.start.trim()) {
    result.ok = false;
    result.start = "required";
  } else if (form.allDay) {
    if (!parseDateOnly(form.start)) {
      result.ok = false;
      result.start = "invalid";
    }
  } else if (!parseDateTimeLocal(form.start)) {
    result.ok = false;
    result.start = "invalid";
  } else if (isDstGap(form.start, form.timeZone)) {
    result.ok = false;
    result.start = "dstGap";
  }

  if (form.end.trim()) {
    if (form.allDay) {
      if (!parseDateOnly(form.end)) {
        result.ok = false;
        result.end = "invalid";
      } else if (!result.start && form.end < form.start) {
        result.ok = false;
        result.end = "beforeStart";
      }
    } else if (!parseDateTimeLocal(form.end)) {
      result.ok = false;
      result.end = "invalid";
    } else if (isDstGap(form.end, form.timeZone)) {
      result.ok = false;
      result.end = "dstGap";
    } else if (!result.start) {
      const startIso = zonedToIso(form.start, form.timeZone);
      const endIso = zonedToIso(form.end, form.timeZone);
      if (startIso && endIso && Date.parse(endIso) <= Date.parse(startIso)) {
        result.ok = false;
        result.end = "beforeStart";
      }
    }
  }
  return result;
}

/** An all-day event is sent as plain dates: Google refuses a time of day there. */
function encodeStartEnd(form: EventForm): { dtstart: string; dtend?: string } {
  if (form.allDay) return { dtstart: form.start, dtend: addDays(form.end || form.start, 1) };
  return { dtstart: zonedToIso(form.start, form.timeZone) ?? form.start, dtend: zonedToIso(form.end, form.timeZone) ?? undefined };
}

export function formToCreateRequest(form: EventForm, accountId: string): Wire.CreateCalendarEventRequest {
  const { dtstart, dtend } = encodeStartEnd(form);
  return {
    account_id: accountId,
    summary: form.summary.trim(),
    description: form.description.trim() || undefined,
    dtstart,
    dtend,
    location: form.location.trim() || undefined,
    all_day: form.allDay,
    add_meet: form.addMeet,
    attendees: form.guests.map(bareEmail).filter(Boolean),
    color: form.color || undefined,
    time_zone: form.allDay ? undefined : form.timeZone,
    calendar_id: form.calendarId || undefined,
    category: form.category || undefined,
    travel_time_minutes: form.travelTime || undefined,
    event_type: form.eventType !== "default" ? form.eventType : undefined,
    reminders: { useDefault: false, overrides: form.reminders.map((r) => ({ ...r })) },
  };
}

/** Guests are sent only when they changed, because sending them forgets who already accepted. */
export function formToUpdateRequest(form: EventForm, opened: Wire.CalendarEvent, editScope?: "single" | "all"): Wire.UpdateCalendarEventRequest {
  const before = eventToForm(opened, form.timeZone);
  const { dtstart, dtend } = encodeStartEnd(form);
  const sameReminders = normalizedReminders(form.reminders) === normalizedReminders(before.reminders);
  return {
    event_id: opened.id,
    summary: form.summary.trim(),
    // An empty text clears the field. Left out, it would stay as it was in Microsoft calendars.
    description: form.description.trim(),
    dtstart,
    dtend,
    location: form.location.trim(),
    all_day: form.allDay,
    attendees: normalizedGuests(form.guests) === normalizedGuests(before.guests) ? undefined : form.guests.map(bareEmail).filter(Boolean),
    color: form.color || undefined,
    time_zone: form.allDay ? undefined : form.timeZone,
    edit_scope: editScope,
    target_calendar_id: form.calendarId || undefined,
    category: form.category || undefined,
    travel_time_minutes: form.travelTime || undefined,
    event_type: form.eventType !== "default" || before.eventType !== "default" ? form.eventType : undefined,
    reminders: sameReminders ? storedReminders(opened) : { useDefault: false, overrides: form.reminders.map((r) => ({ ...r })) },
  };
}

/** The reminders as they are, which may be the default ones of the calendar. */
function storedReminders(event: Wire.CalendarEvent): Wire.UpdateCalendarEventRequest["reminders"] {
  return event.reminders_json ? (JSON.parse(event.reminders_json) as Wire.UpdateCalendarEventRequest["reminders"]) : undefined;
}

function normalizedGuests(guests: readonly string[]): string {
  return guests.map((g) => addressOf(g)).filter(Boolean).sort().join(",");
}

function normalizedReminders(reminders: readonly ReminderOverride[]): string {
  return reminders.map((r) => r.minutes).sort((a, b) => a - b).join(",");
}

export function isFormDirty(current: EventForm, baseline: EventForm): boolean {
  return (
    current.summary !== baseline.summary ||
    current.description !== baseline.description ||
    current.calendarId !== baseline.calendarId ||
    current.addMeet !== baseline.addMeet ||
    current.allDay !== baseline.allDay ||
    current.start !== baseline.start ||
    current.end !== baseline.end ||
    current.timeZone !== baseline.timeZone ||
    current.location !== baseline.location ||
    current.color !== baseline.color ||
    current.category !== baseline.category ||
    current.travelTime !== baseline.travelTime ||
    current.eventType !== baseline.eventType ||
    normalizedReminders(current.reminders) !== normalizedReminders(baseline.reminders) ||
    normalizedGuests(current.guests) !== normalizedGuests(baseline.guests)
  );
}

/** What the person changed since `base`, on top of what changed elsewhere since then. */
export function rebaseForm(mine: EventForm, base: EventForm, latest: EventForm): EventForm {
  const changed = (key: keyof EventForm) => JSON.stringify(mine[key]) !== JSON.stringify(base[key]);
  const time = ["allDay", "start", "end", "timeZone"] as const;
  const kept = (Object.keys(mine) as (keyof EventForm)[]).filter((key) => ((time as readonly string[]).includes(key) ? time.some(changed) : changed(key)));
  return { ...latest, ...Object.fromEntries(kept.map((key) => [key, mine[key]])) };
}

/** Compares the event as opened against a freshly read copy to detect edits made elsewhere. */
export function diffEvents(
  opened: Wire.CalendarEvent,
  latest: Wire.CalendarEvent,
  fallbackTimeZone: string,
): EventChange[] {
  const a = eventToForm(opened, fallbackTimeZone);
  const b = eventToForm(latest, fallbackTimeZone);
  const changes: EventChange[] = [];
  const check = (field: EventDiffField, before: string, after: string) => {
    if (before !== after) changes.push({ field, before, after });
  };
  check("summary", a.summary, b.summary);
  check("description", a.description, b.description);
  check("allDay", String(a.allDay), String(b.allDay));
  check("time", `${a.start}|${a.end}|${a.timeZone}`, `${b.start}|${b.end}|${b.timeZone}`);
  check("location", a.location, b.location);
  check("guests", normalizedGuests(a.guests), normalizedGuests(b.guests));
  check("calendar", a.calendarId, b.calendarId);
  check("category", a.category, b.category);
  check("travelTime", String(a.travelTime), String(b.travelTime));
  check("eventType", a.eventType, b.eventType);
  check("color", a.color, b.color);
  check("reminders", normalizedReminders(a.reminders), normalizedReminders(b.reminders));
  check("recurrence", opened.recurrence_rule ?? "", latest.recurrence_rule ?? "");
  return changes;
}

export type FreeBusyItem = { start: string; end: string };
export type BusyIntervalMs = readonly [startMs: number, endMs: number];

export function mergeBusyIntervals(busy: readonly FreeBusyItem[]): BusyIntervalMs[] {
  const parsed: Array<[number, number]> = [];
  for (const item of busy) {
    const s = Date.parse(item.start);
    const e = Date.parse(item.end);
    if (!Number.isNaN(s) && !Number.isNaN(e) && s < e) parsed.push([s, e]);
  }
  if (parsed.length <= 1) return parsed;
  parsed.sort((a, b) => a[0] - b[0]);
  const first = parsed[0];
  if (!first) return [];
  const merged: Array<[number, number]> = [first];
  for (let i = 1; i < parsed.length; i++) {
    const prev = merged[merged.length - 1];
    const curr = parsed[i];
    if (!prev || !curr) continue;
    if (curr[0] <= prev[1]) {
      if (curr[1] > prev[1]) prev[1] = curr[1];
    } else {
      merged.push(curr);
    }
  }
  return merged;
}

export function parseClockMinutes(value: string | null, fallbackHour: number): number {
  if (!value) return fallbackHour * 60;
  const parts = value.split(":");
  const h = Number(parts[0]);
  const m = Number(parts[1] ?? "0");
  return Number.isFinite(h) ? h * 60 + (Number.isFinite(m) ? m : 0) : fallbackHour * 60;
}

export function findAvailableSlots(params: {
  timeMinMs: number;
  timeMaxMs: number;
  durationMs: number;
  stepMs: number;
  timeZone: string;
  workStartMin: number;
  workEndMin: number;
  hideWeekends: boolean;
  busy: readonly FreeBusyItem[];
  maxResults?: number;
}): Array<{ startMs: number; endMs: number }> {
  const { timeMinMs, timeMaxMs, durationMs, stepMs, timeZone, workStartMin, workEndMin, hideWeekends, busy, maxResults = 10 } = params;
  const mergedBusy = mergeBusyIntervals(busy);
  const found: Array<{ startMs: number; endMs: number }> = [];
  let cursor = timeMinMs;
  let busyIdx = 0;

  while (cursor + durationMs <= timeMaxMs && found.length < maxResults) {
    const slotEnd = cursor + durationMs;
    while (busyIdx < mergedBusy.length) {
      const interval = mergedBusy[busyIdx];
      if (!interval || interval[1] > cursor) break;
      busyIdx++;
    }
    const currentBusy = mergedBusy[busyIdx];
    if (currentBusy && currentBusy[0] < slotEnd) {
      cursor += stepMs;
      continue;
    }

    const startWall = readZoneParts(cursor, timeZone);
    const startMin = startWall.hour * 60 + startWall.minute;
    const isWeekend = startWall.weekday === "Sat" || startWall.weekday === "Sun";
    if (!(hideWeekends && isWeekend) && startMin >= workStartMin && startMin < workEndMin) {
      const endWall = readZoneParts(slotEnd, timeZone);
      const endMin = endWall.hour * 60 + endWall.minute;
      const sameDay =
        startWall.year === endWall.year && startWall.month === endWall.month && startWall.day === endWall.day;
      if (sameDay && endMin <= workEndMin) {
        found.push({ startMs: cursor, endMs: slotEnd });
      }
    }
    cursor += stepMs;
  }
  return found;
}

export function formatSlotRange(startMs: number, endMs: number, timeZone: string): string {
  const startFmt = new Intl.DateTimeFormat(undefined, {
    timeZone,
    weekday: "short",
    month: "short",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
    hourCycle: "h23",
  });
  const endFmt = new Intl.DateTimeFormat(undefined, {
    timeZone,
    hour: "2-digit",
    minute: "2-digit",
    hourCycle: "h23",
  });
  return `${startFmt.format(startMs)} - ${endFmt.format(endMs)}`;
}

export function formatInZone(date: Date, timeZone: string): string {
  return new Intl.DateTimeFormat(undefined, {
    timeZone,
    weekday: "short",
    month: "short",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
    hourCycle: "h23",
  }).format(date);
}

export function formatFormDate(value: string, allDay: boolean, timeZone: string): string {
  if (!value) return "";
  if (allDay) {
    const d = parseDateOnly(value);
    if (!d) return value;
    return new Date(d.year, d.month - 1, d.day).toLocaleDateString(undefined, {
      weekday: "short",
      month: "short",
      day: "numeric",
      year: "numeric",
    });
  }
  const iso = zonedToIso(value, timeZone);
  if (!iso) return value;
  return formatInZone(new Date(iso), timeZone);
}
