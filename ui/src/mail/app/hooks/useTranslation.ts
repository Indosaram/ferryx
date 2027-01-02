import { useState, useCallback, useRef } from "react";
import { getMailItem, MAIL_TRANSLATION_CONFIG_STORAGE_KEY } from "@/lib/storageKeys";
import * as api from "../api";
import { mailErrorCode, mailErrorMessage } from "../mail_errors";
import { tr } from "../i18n/language";
import i18next from "i18next";
import type { TranslationConfig, TranslationProvider } from "../types";

export const SUPPORTED_LANGUAGES = [
  { code: "en", name: "English" },
  { code: "ko", name: "Korean" },
  { code: "ja", name: "Japanese" },
  { code: "zh", name: "Chinese" },
  { code: "es", name: "Spanish" },
  { code: "fr", name: "French" },
  { code: "de", name: "German" },
  { code: "pt", name: "Portuguese" },
  { code: "ru", name: "Russian" },
  { code: "it", name: "Italian" },
  { code: "ar", name: "Arabic" },
  { code: "hi", name: "Hindi" },
] as const;

export const SUPPORTED_LANGUAGE_CODES = SUPPORTED_LANGUAGES.map((l) => l.code);

export type LanguageCode = (typeof SUPPORTED_LANGUAGES)[number]["code"];

const STORAGE_KEY = MAIL_TRANSLATION_CONFIG_STORAGE_KEY;

function isSupportedLanguage(code: string | undefined): code is LanguageCode {
  return !!code && (SUPPORTED_LANGUAGE_CODES as readonly string[]).includes(code);
}

// The user's browser language (e.g. "ko-KR" -> "ko"), or English when Maho
// Mail cannot translate into it.
function browserLanguage(): LanguageCode {
  const base = (typeof navigator !== "undefined" ? navigator.language : "")
    .split("-")[0]
    ?.toLowerCase();
  return isSupportedLanguage(base) ? base : "en";
}

const DEFAULT_CONFIG: TranslationConfig = {
  provider: "byok",
  defaultTargetLang: "en",
  alwaysTranslateFrom: [],
};

function loadConfig(): TranslationConfig {
  try {
    const raw = getMailItem(STORAGE_KEY);
    if (raw) return JSON.parse(raw) as TranslationConfig;
  } catch {
    // Fall through
  }
  return { ...DEFAULT_CONFIG, defaultTargetLang: browserLanguage() };
}

// The language mail is translated into: the saved choice, else the browser
// language. Previously the manual Translate action ignored the saved choice and
// always used a hardcoded Korean target that the UI offered no way to change.
export function getTranslationTargetLang(): LanguageCode {
  const saved = loadConfig().defaultTargetLang;
  return isSupportedLanguage(saved) ? saved : browserLanguage();
}

// Persists the target language picked in the translation bar.
export function saveTranslationTargetLang(lang: LanguageCode): void {
  const config = { ...loadConfig(), defaultTargetLang: lang };
  localStorage.setItem(STORAGE_KEY, JSON.stringify(config));
  window.dispatchEvent(new Event("maho-translation-config-changed"));
}

interface TranslationState {
  translatedText: string | null;
  translatedHtml: string | null;
  isTranslating: boolean;
  error: string | null;
  /** Wire code of `error` when it came from the mail backend (see mail_errors.ts). */
  errorCode: string | null;
  fromLang: LanguageCode;
  toLang: LanguageCode;
  isModelLoading: boolean;
  partialFailureCount: number;
}

export function useTranslation() {
  const [state, setState] = useState<TranslationState>(() => ({
    translatedText: null,
    translatedHtml: null,
    isTranslating: false,
    error: null,
    errorCode: null,
    fromLang: "en",
    toLang: getTranslationTargetLang(),
    isModelLoading: false,
    partialFailureCount: 0,
  }));
  // Bumped per request and on clear so a late result for a previously shown
  // email never lands on the current one.
  const requestIdRef = useRef(0);

  const translate = useCallback(async (text: string, from?: string, to?: string) => {
    const config = loadConfig();
    const fromLang = (from ?? state.fromLang) as LanguageCode;
    const toLang = (to ?? state.toLang) as LanguageCode;

    if (!text.trim()) return;

    if (fromLang === toLang) {
      setState((s) => ({ ...s, error: i18next.t("translation.sameLanguage"), errorCode: null }));
      return;
    }

    if (config.provider === "skip") {
      setState((s) => ({ ...s, error: i18next.t("email.translationDisabled"), errorCode: null }));
      return;
    }

    const requestId = ++requestIdRef.current;
    setState((s) => ({ ...s, isTranslating: true, error: null, errorCode: null, fromLang, toLang }));

    try {
      let result: string;
      if (config.provider === "local") {
        result = await api.translateLocal({ text, targetLang: toLang, sourceLang: fromLang });
      } else {
        result = await api.translateText({ text, targetLang: toLang, sourceLang: fromLang });
      }
      if (requestId !== requestIdRef.current) return;
      setState((s) => ({ ...s, translatedText: result, translatedHtml: result, isTranslating: false }));
    } catch (err) {
      if (requestId !== requestIdRef.current) return;
      const message = mailErrorMessage(
        err,
        tr("Couldn't translate this message.", "이 메시지를 번역하지 못했습니다."),
      );
      setState((s) => ({ ...s, error: message, errorCode: mailErrorCode(err), isTranslating: false }));
    }
  }, [state.fromLang, state.toLang]);

  const translateHtml = useCallback(async (html: string, from?: string, to?: string) => {
    await translate(html, from, to);
  }, [translate]);

  const setFromLang = useCallback((lang: LanguageCode) => {
    setState((s) => ({ ...s, fromLang: lang, translatedText: null, translatedHtml: null }));
  }, []);

  const setToLang = useCallback((lang: LanguageCode) => {
    setState((s) => ({ ...s, toLang: lang, translatedText: null, translatedHtml: null }));
  }, []);

  const clearTranslation = useCallback(() => {
    requestIdRef.current += 1;
    setState((s) => ({ ...s, translatedText: null, translatedHtml: null, error: null, errorCode: null, isTranslating: false }));
  }, []);

  const cleanup = useCallback(() => {
    // No-op: BYOK/local don't need browser-side cleanup
  }, []);

  return {
    ...state,
    translate,
    translateHtml,
    setFromLang,
    setToLang,
    clearTranslation,
    cleanup,
    SUPPORTED_LANGUAGES,
  };
}

export type { TranslationConfig, TranslationProvider };
