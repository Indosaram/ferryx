import { afterEach, describe, expect, it, vi } from "vitest";
import { MAIL_LANGUAGE_OVERRIDE_STORAGE_KEY } from "../../../../lib/storageKeys";
import { parseMailBehaviorPrefs } from "../../hooks/useSettings";
import { appLanguage, intlLocale, readMailLanguageOverride, resolveMailLanguage, writeMailLanguageOverride } from "../language";

function stubLanguages(languages: string[]) {
  vi.spyOn(navigator, "languages", "get").mockReturnValue(languages);
  vi.spyOn(navigator, "language", "get").mockReturnValue(languages[0] ?? "");
}

describe("mail language", () => {
  afterEach(() => {
    vi.restoreAllMocks();
    localStorage.clear();
  });

  it("follows the app (system) language when the user made no explicit mail choice", () => {
    stubLanguages(["ko-KR", "en-US"]);
    expect(appLanguage()).toBe("ko");
    expect(resolveMailLanguage()).toBe("ko");
  });

  it("uses the first supported app language and falls back to English", () => {
    stubLanguages(["fr-FR", "ko"]);
    expect(appLanguage()).toBe("ko");
    stubLanguages(["fr-FR", "de-DE"]);
    expect(appLanguage()).toBe("en");
  });

  it("keeps an explicit mail override over the app language", () => {
    stubLanguages(["ko-KR"]);
    writeMailLanguageOverride("en");
    expect(localStorage.getItem(MAIL_LANGUAGE_OVERRIDE_STORAGE_KEY)).toBe("en");
    expect(resolveMailLanguage()).toBe("en");
    writeMailLanguageOverride(null);
    expect(readMailLanguageOverride()).toBeNull();
    expect(resolveMailLanguage()).toBe("ko");
  });

  it("treats only a stored en/ko language pref as explicit", () => {
    expect(parseMailBehaviorPrefs("{}").language).toBeNull();
    expect(parseMailBehaviorPrefs(JSON.stringify({ language: "system" })).language).toBeNull();
    expect(parseMailBehaviorPrefs(JSON.stringify({ language: "ko" })).language).toBe("ko");
    expect(parseMailBehaviorPrefs(null).language).toBeNull();
  });

  it("maps the mail language to an Intl locale", () => {
    expect(intlLocale("ko")).toBe("ko-KR");
    expect(intlLocale("en")).toBe("en-US");
    expect(intlLocale(undefined)).toBe("en-US");
  });
});
