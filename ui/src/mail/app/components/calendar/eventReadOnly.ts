import type { CalendarEvent, GoogleCalendarEntry } from "../../types";

/** A known calendar is writable only for owner/writer roles; an unknown calendar is treated as writable. */
export function isCalendarReadOnly(calendarId: string | null | undefined, calendars: readonly GoogleCalendarEntry[]): boolean {
  const calendar = calendars.find(c => c.calendar_id === calendarId);
  return calendar ? !["owner", "writer"].includes(calendar.access_role || "") : false;
}

export function isEventReadOnly(event: CalendarEvent, calendars: readonly GoogleCalendarEntry[]): boolean {
  return isCalendarReadOnly(event.google_calendar_id, calendars);
}
