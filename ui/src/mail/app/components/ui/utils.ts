import i18n from "i18next";
import { intlLocale } from "../../i18n/language";

export function getInitials(name: string): string {
  return name
    .split(/[\s@]+/)
    .filter(Boolean)
    .slice(0, 2)
    .map((s) => s[0])
    .join("")
    .toUpperCase();
}

export function formatFileSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

/** The mail UI language, for Intl formatters (see i18n/language.ts). */
export function mailIntlLocale(language?: string): string {
  return intlLocale(language ?? i18n.resolvedLanguage ?? i18n.language);
}

const relativeTimeFormatterCache = new Map<string, Intl.RelativeTimeFormat>();
const shortDateSameYearCache = new Map<string, Intl.DateTimeFormat>();
const shortDateWithYearCache = new Map<string, Intl.DateTimeFormat>();

function getRelativeTimeFormatter(locale: string): Intl.RelativeTimeFormat {
  let formatter = relativeTimeFormatterCache.get(locale);
  if (!formatter) {
    formatter = new Intl.RelativeTimeFormat(locale, { numeric: "auto", style: "narrow" });
    relativeTimeFormatterCache.set(locale, formatter);
  }
  return formatter;
}

function getShortDateFormatter(locale: string, sameYear: boolean): Intl.DateTimeFormat {
  const cache = sameYear ? shortDateSameYearCache : shortDateWithYearCache;
  let formatter = cache.get(locale);
  if (!formatter) {
    formatter = new Intl.DateTimeFormat(locale, {
      month: "short",
      day: "numeric",
      ...(sameYear ? {} : { year: "numeric" }),
    });
    cache.set(locale, formatter);
  }
  return formatter;
}

/**
 * A calendar date in the mail language: "Mar 20" / "3월 20일" this year, with the year added for any
 * other year ("Mar 20, 2024" / "2024년 3월 20일") so old mail is never ambiguous.
 */
export function formatShortDate(date: Date, now: Date = new Date(), language?: string): string {
  const sameYear = date.getFullYear() === now.getFullYear();
  return getShortDateFormatter(mailIntlLocale(language), sameYear).format(date);
}

/** Relative time ("10m ago" / "10분 전", "yesterday" / "어제") in the mail language. */
export function formatRelativeDate(dateStr: string, language?: string): string {
  const date = new Date(dateStr);
  const dateMs = date.getTime();
  if (Number.isNaN(dateMs)) return "";

  const now = new Date();
  const diffMs = now.getTime() - dateMs;
  if (diffMs < 0) return formatShortDate(date, now, language);

  const diffMins = Math.floor(diffMs / 60000);
  if (diffMins < 1) return i18n.t("dates.justNow", { lng: language });
  const diffHours = Math.floor(diffMs / 3600000);
  const diffDays = Math.floor(diffMs / 86400000);

  if (diffDays < 7) {
    const rtf = getRelativeTimeFormatter(mailIntlLocale(language));
    if (diffMins < 60) return rtf.format(-diffMins, "minute");
    if (diffHours < 24) return rtf.format(-diffHours, "hour");
    return rtf.format(-diffDays, "day");
  }
  return formatShortDate(date, now, language);
}
