import { afterEach, describe, expect, it, vi } from "vitest";
import { MAIL_LANGUAGE_OVERRIDE_STORAGE_KEY } from "../../../../lib/storageKeys";
import { parseMailBehaviorPrefs } from "../../hooks/useSettings";
import { appLanguage, intlLocale, readMailLanguageOverride, resolveMailLanguage, tr, writeMailLanguageOverride } from "../language";

function stubLanguages(languages: string[]) {
  vi.spyOn(navigator, "languages", "get").mockReturnValue(languages);
  vi.spyOn(navigator, "language", "get").mockReturnValue(languages[0] ?? "");
}

describe("mail language", () => {
  afterEach(() => {
    vi.restoreAllMocks();
    localStorage.clear();
  });

  it("is English on a Korean system", () => {
    stubLanguages(["ko-KR", "en-US"]);
    expect(appLanguage()).toBe("en");
    expect(resolveMailLanguage()).toBe("en");
  });

  it("keeps an explicit mail override over the app language", () => {
    writeMailLanguageOverride("ko");
    expect(localStorage.getItem(MAIL_LANGUAGE_OVERRIDE_STORAGE_KEY)).toBe("ko");
    expect(resolveMailLanguage()).toBe("ko");
    expect(tr("Open", "열기")).toBe("Open");
    writeMailLanguageOverride(null);
    expect(readMailLanguageOverride()).toBeNull();
    expect(resolveMailLanguage()).toBe("en");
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
