import type { MailSource } from "../data/source";

export type CalendarPrefs = {
  hide_weekends: boolean;
  week_start: 0 | 1;
  working_hours_start: string;
  working_hours_end: string;
  default_reminder_minutes: number;
};

export const DEFAULT_CALENDAR_PREFS: CalendarPrefs = {
  hide_weekends: false,
  week_start: 0,
  working_hours_start: "09:00",
  working_hours_end: "18:00",
  default_reminder_minutes: 10,
};

export const CALENDAR_PREF_KEYS = {
  hide_weekends: "calendar.hide_weekends",
  week_start: "calendar.week_start",
  working_hours_start: "calendar.working_hours_start",
  working_hours_end: "calendar.working_hours_end",
  default_reminder_minutes: "calendar.default_reminder_minutes",
} as const satisfies Record<keyof CalendarPrefs, string>;

export const REMINDER_OPTIONS = [5, 10, 15, 30, 60] as const;

export const CALDAV_PRESETS = {
  icloud: "https://caldav.icloud.com/",
  fastmail: "https://caldav.fastmail.com/dav/",
  custom: "",
} as const;

export const HOLIDAY_LOCALES = [
  "en_US",
  "en_GB",
  "ko_KR",
  "ja_JP",
  "de_DE",
  "fr_FR",
  "en_CA",
  "en_AU",
] as const;
export type HolidayLocale = (typeof HOLIDAY_LOCALES)[number];

export const CATEGORY_COLORS = [
  { hex: "#2563EB", key: "blue" },
  { hex: "#16A34A", key: "green" },
  { hex: "#D97706", key: "amber" },
  { hex: "#DC2626", key: "red" },
  { hex: "#7C3AED", key: "purple" },
  { hex: "#0D9488", key: "teal" },
  { hex: "#DB2777", key: "pink" },
  { hex: "#475569", key: "slate" },
] as const;
export type CategoryColorKey = (typeof CATEGORY_COLORS)[number]["key"];

export const isValidClock = (value: string): boolean => /^([01]\d|2[0-3]):([0-5]\d)$/.test(value.trim());

export const isValidIsoDate = (value: string): boolean => {
  const match = /^(\d{4})-(\d{2})-(\d{2})$/.exec(value.trim());
  if (!match) return false;
  const year = Number(match[1]);
  const month = Number(match[2]);
  const day = Number(match[3]);
  const date = new Date(year, month - 1, day);
  return date.getFullYear() === year && date.getMonth() === month - 1 && date.getDate() === day;
};

export type WorkingHoursCheck = "ok" | "empty" | "format" | "order";

export function validateWorkingHours(start: string, end: string): WorkingHoursCheck {
  const from = start.trim();
  const to = end.trim();
  if (!from || !to) return "empty";
  if (!isValidClock(from) || !isValidClock(to)) return "format";
  if (from >= to) return "order";
  return "ok";
}

export function parseCalendarPrefs(raw: Partial<Record<keyof CalendarPrefs, string | null | undefined>>): CalendarPrefs {
  const reminder =
    raw.default_reminder_minutes !== undefined && raw.default_reminder_minutes !== null
      ? Number.parseInt(raw.default_reminder_minutes, 10)
      : Number.NaN;
  return {
    hide_weekends: raw.hide_weekends === "true",
    week_start: raw.week_start === "1" ? 1 : 0,
    working_hours_start:
      raw.working_hours_start && isValidClock(raw.working_hours_start)
        ? raw.working_hours_start.trim()
        : DEFAULT_CALENDAR_PREFS.working_hours_start,
    working_hours_end:
      raw.working_hours_end && isValidClock(raw.working_hours_end)
        ? raw.working_hours_end.trim()
        : DEFAULT_CALENDAR_PREFS.working_hours_end,
    default_reminder_minutes:
      Number.isFinite(reminder) && reminder > 0 ? reminder : DEFAULT_CALENDAR_PREFS.default_reminder_minutes,
  };
}

export async function readCalendarPrefs(source: MailSource): Promise<CalendarPrefs> {
  const entries = Object.entries(CALENDAR_PREF_KEYS) as [keyof CalendarPrefs, string][];
  const values = await Promise.all(
    entries.map(async ([field, key]) => [field, await source.call("GetAppSetting", key)] as const),
  );
  const raw: Partial<Record<keyof CalendarPrefs, string | null>> = {};
  for (const [field, value] of values) raw[field] = value;
  return parseCalendarPrefs(raw);
}

export async function writeCalendarPref<Key extends keyof CalendarPrefs>(
  source: MailSource,
  key: Key,
  value: CalendarPrefs[Key],
): Promise<void> {
  await source.call("SetAppSetting", CALENDAR_PREF_KEYS[key], String(value));
}
