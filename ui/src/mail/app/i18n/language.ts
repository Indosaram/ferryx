import { MAIL_LANGUAGE_OVERRIDE_STORAGE_KEY } from "../../../lib/storageKeys";

export type MailLanguage = "en" | "ko";

export function isMailLanguage(value: unknown): value is MailLanguage {
  return value === "en" || value === "ko";
}

/**
 * The app's UI language. Ferryx has no language setting of its own, so its UI language is the one the
 * system reports to the webview (`navigator.languages`); the first supported entry wins, else English.
 */
export function appLanguage(): MailLanguage {
  if (typeof navigator === "undefined") return "en";
  const preferred = navigator.languages?.length ? navigator.languages : [navigator.language];
  for (const tag of preferred) {
    const base = (tag ?? "").split("-")[0]?.toLowerCase();
    if (isMailLanguage(base)) return base;
  }
  return "en";
}

/** The mail language the user chose explicitly in mail settings, or null when mail follows the app. */
export function readMailLanguageOverride(): MailLanguage | null {
  try {
    const stored = localStorage.getItem(MAIL_LANGUAGE_OVERRIDE_STORAGE_KEY);
    return isMailLanguage(stored) ? stored : null;
  } catch {
    return null;
  }
}

export function writeMailLanguageOverride(language: MailLanguage | null): void {
  try {
    if (language) localStorage.setItem(MAIL_LANGUAGE_OVERRIDE_STORAGE_KEY, language);
    else localStorage.removeItem(MAIL_LANGUAGE_OVERRIDE_STORAGE_KEY);
  } catch {
    // Storage can be unavailable (private mode, tests); the language then follows the app.
  }
}

/** The language mail renders in: an explicit mail override, else the app language. */
export function resolveMailLanguage(override: MailLanguage | null = readMailLanguageOverride()): MailLanguage {
  return override ?? appLanguage();
}

/**
 * A table of words in both languages that reads in the language current at each lookup, so a
 * shared `COPY.title` follows the app language without every caller passing it.
 */
export function localized<T extends object>(copies: Readonly<Record<MailLanguage, T>>): T {
  return new Proxy(copies.en, {
    get: (_target, key) => Reflect.get(copies[resolveMailLanguage()], key),
  });
}

/** One phrase in the language current at the call: for words used in a single place. */
export function tr(en: string, ko: string): string {
  return resolveMailLanguage() === "ko" ? ko : en;
}

/** BCP 47 locale for Intl formatters in the given mail language. */
export function intlLocale(language: string | undefined): string {
  return language === "ko" ? "ko-KR" : "en-US";
}
