import i18n from "i18next";
import { initReactI18next } from "react-i18next";
import en from "./locales/en.json";
import ko from "./locales/ko.json";
import * as api from "../api";
import { parseMailBehaviorPrefs } from "../hooks/useSettings";
import { resolveMailLanguage, writeMailLanguageOverride } from "./language";

// Initialised synchronously in the language mail will render in, so the first paint is never in the
// wrong language: the user's explicit mail choice if one was saved, else the app language.
void i18n.use(initReactI18next).init({
  resources: {
    en: { translation: en },
    ko: { translation: ko },
  },
  lng: resolveMailLanguage(),
  fallbackLng: "en",
  interpolation: { escapeValue: false },
});

const applyLanguage = () => {
  const next = resolveMailLanguage();
  if (i18n.language !== next) void i18n.changeLanguage(next);
};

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
