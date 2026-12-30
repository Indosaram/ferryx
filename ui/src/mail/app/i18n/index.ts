import i18n from "i18next";
import { initReactI18next } from "react-i18next";
import en from "./locales/en.json";
import * as api from "../api";
import { parseMailBehaviorPrefs } from "../hooks/useSettings";
import { resolveMailLanguage, writeMailLanguageOverride } from "./language";

let koLoadPromise: Promise<void> | null = null;
function ensureLocaleLoaded(lng: string): Promise<void> {
  if (lng !== "ko" || i18n.hasResourceBundle("ko", "translation")) {
    return Promise.resolve();
  }
  if (!koLoadPromise) {
    koLoadPromise = import("./locales/ko.json").then((mod) => {
      i18n.addResourceBundle("ko", "translation", mod.default, true, true);
    });
  }
  return koLoadPromise;
}

const initialLanguage = resolveMailLanguage();

// Initialise synchronously with English fallback; lazy-load secondary locales (e.g. ko.json)
// so non-Korean sessions do not eagerly parse or bundle unused translations.
void i18n.use(initReactI18next).init({
  resources: {
    en: { translation: en },
  },
  lng: "en",
  fallbackLng: "en",
  interpolation: { escapeValue: false },
});

const applyLanguage = () => {
  const next = resolveMailLanguage();
  if (i18n.language === next && i18n.hasResourceBundle(next, "translation")) return;
  void ensureLocaleLoaded(next).then(() => {
    if (i18n.language !== next) void i18n.changeLanguage(next);
  });
};

if (initialLanguage !== "en") {
  applyLanguage();
}

/** Re-reads the stored mail preference: a `language` key there is an explicit user choice. */
const syncLanguage = () => {
  void api.getAppSetting("mail_behavior_prefs").then(
    (raw) => {
      writeMailLanguageOverride(raw ? parseMailBehaviorPrefs(raw).language : null);
      applyLanguage();
    },
    () => {
      // Backend unavailable: keep the cached override / app language already applied.
      applyLanguage();
    },
  );
};

if (typeof window !== "undefined") {
  syncLanguage();
  window.addEventListener("focus", syncLanguage);
  // The app language follows the system language; pick up a change while running.
  window.addEventListener("languagechange", applyLanguage);
}

export default i18n;
