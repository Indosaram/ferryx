/** The moments a message can be put off to, in local time. */
export const QUICK = ["laterToday", "tomorrowMorning", "tomorrowEvening", "thisWeekend", "nextWeek", "nextMonth"] as const;
export type Quick = (typeof QUICK)[number];

/** A Saturday's "this weekend" is the next one. */
export function quickTime(option: Quick, now: Date): Date {
  const at = new Date(now);
  if (option === "laterToday") {
    at.setHours(at.getHours() + 3);
    return at;
  }
  const days = { tomorrowMorning: 1, tomorrowEvening: 1, thisWeekend: (6 - at.getDay() + 7) % 7 || 7, nextWeek: 7, nextMonth: 30 }[option];
  at.setDate(at.getDate() + days);
  at.setHours(option === "tomorrowEvening" ? 18 : 9, 0, 0, 0);
  return at;
}

/** Null for anything that is not a day and a time of the calendar, such as February 30. */
export function typedTime(day: string, time: string): Date | null {
  const date = /^(\d{4})-(\d{2})-(\d{2})$/.exec(day.trim());
  const clock = /^(\d{1,2}):(\d{2})$/.exec(time.trim());
  if (!date || !clock) return null;
  const [, year, month, dayOfMonth] = date.map(Number) as [number, number, number, number];
  const [, hour, minute] = clock.map(Number) as [number, number, number];
  if (hour > 23 || minute > 59) return null;
  const at = new Date(year, month - 1, dayOfMonth, hour, minute);
  return at.getMonth() === month - 1 && at.getDate() === dayOfMonth ? at : null;
}

const sameDay = (a: Date, b: Date) => a.toDateString() === b.toDateString();

/** The time of today's mail, the day of older mail. */
export function listDate(date: string, now: Date): string {
  const at = new Date(date);
  if (Number.isNaN(at.getTime())) return "";
  if (sameDay(at, now)) return at.toLocaleTimeString(undefined, { hour: "numeric", minute: "2-digit" });
  return at.toLocaleDateString(undefined, { month: "short", day: "numeric", ...(at.getFullYear() === now.getFullYear() ? {} : { year: "numeric" }) });
}

export const dayAndTime = (at: Date): string => at.toLocaleString(undefined, { weekday: "short", month: "short", day: "numeric", hour: "numeric", minute: "2-digit" });
