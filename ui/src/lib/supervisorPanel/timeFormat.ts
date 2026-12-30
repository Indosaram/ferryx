// One place for the supervisor's times, so every surface says them the same way.

import { resolveMailLanguage, type MailLanguage } from "../../mail/app/i18n/language";

const MINUTE_MS = 60_000;

let clockFormatter: Intl.DateTimeFormat | null = null;

/** A wall-clock time in the owner's own locale and hour cycle (never UTC). */
export function clockTime(ms: number): string {
  clockFormatter ??= new Intl.DateTimeFormat(undefined, { hour: "numeric", minute: "2-digit" });
  return clockFormatter.format(new Date(ms));
}

/** How long something has lasted: "1 min" .. "119 min", then whole hours ("2 h"). */
export function elapsedLabel(ms: number, language: MailLanguage = resolveMailLanguage()): string {
  const minutes = Math.max(1, Math.floor(ms / MINUTE_MS));
  if (language === "ko") return minutes < 120 ? `${minutes}분` : `${Math.floor(minutes / 60)}시간`;
  return minutes < 120 ? `${minutes} min` : `${Math.floor(minutes / 60)} h`;
}

/** How long ago: "just now" under a minute, else "13 min ago" ("13분 전"). */
export function agoLabel(ms: number, language: MailLanguage = resolveMailLanguage()): string {
  if (language === "ko") return ms < MINUTE_MS ? "방금" : `${elapsedLabel(ms, language)} 전`;
  return ms < MINUTE_MS ? "just now" : `${elapsedLabel(ms, language)} ago`;
}

/** The elapsed label since `sinceMs`, or null when the start is unknown. */
export function elapsedSince(sinceMs: number | null, nowMs: number): string | null {
  return sinceMs === null ? null : elapsedLabel(nowMs - sinceMs);
}
