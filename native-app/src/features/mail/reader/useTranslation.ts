import { useEffect, useRef, useState } from "react";

import { askOffline, canTranslate, translate } from "../../../../modules/ferryx-mail-webview";
import { detectLanguage } from "../../../../../packages/mail-html/src/languageDetect";
import { mailError, type Wire } from "../data";
import { useNotices } from "./Notices";
import { useTranslationChoice } from "./settings";
import { readerWords } from "./words";

export const LANGUAGES: Readonly<Record<string, string>> = {
  en: "English",
  ko: "Korean",
  ja: "Japanese",
  zh: "Chinese",
  es: "Spanish",
  fr: "French",
  de: "German",
  pt: "Portuguese",
  ru: "Russian",
  it: "Italian",
  ar: "Arabic",
  hi: "Hindi",
};

/** A longer message is translated by itself only when asked. */
const AUTOMATIC_LENGTH = 8 * 1024;
const say = readerWords.translation;

const phoneLanguage = (): string => {
  const [base = ""] = Intl.DateTimeFormat().resolvedOptions().locale.toLowerCase().split("-");
  return base in LANGUAGES ? base : "en";
};

export type Translation = { from: string; to: string; /** In the order of the text of the message; one piece for plain text. */ segments: readonly string[] };

/** The translation of one message, made on the phone. `available` is false where the system has no translator. */
export function useTranslation({ id, body_html: html, body_text: text, snippet }: Wire.Email) {
  const { fail } = useNotices();
  const [choice, setChoice] = useTranslationChoice();
  const [working, setWorking] = useState(false);
  const [shown, setShown] = useState<Translation | null>(null);
  const [original, setOriginal] = useState(false);
  const tries = useRef(0);
  const to = choice.defaultTargetLang && choice.defaultTargetLang in LANGUAGES ? choice.defaultTargetLang : phoneLanguage();
  const plain = text?.trim() ? text : snippet;

  const clear = () => {
    tries.current += 1;
    setWorking(false);
    setShown(null);
    setOriginal(false);
  };

  async function start(target = to): Promise<void> {
    if (choice.provider === "skip") return fail(say.disabled);
    if (target !== to) setChoice((now) => ({ ...now, defaultTargetLang: target }));
    clear();
    const mine = tries.current;
    setWorking(true);
    try {
      const segments = html ? (await askOffline({ kind: "segments", html })).segments : plain.trim() ? [plain] : [];
      if (mine !== tries.current) return;
      if (segments.length === 0) return fail(say.nothing);
      const languages = Object.keys(LANGUAGES);
      const answer = await translate(segments, detectLanguage(segments.join(" "), languages) ?? detectLanguage(plain, languages) ?? "en", target);
      if (mine !== tries.current) return;
      if (answer.from === target) return fail(say.same);
      setShown({ from: answer.from, to: target, segments: answer.segments });
    } catch (error) {
      if (mine !== tries.current) return;
      const { code } = mailError(error);
      if (code !== "TRANSLATION_CANCELLED") fail(code === "TRANSLATION_UNAVAILABLE" ? say.unavailable : say.failed);
    } finally {
      if (mine === tries.current) setWorking(false);
    }
  }

  // Languages that the person always wants translated. Each message is tried once.
  const latest = useRef(start);
  latest.current = start;
  const automatic = useRef<string | null>(null);
  useEffect(() => {
    if (!canTranslate() || choice.provider === "skip" || choice.alwaysTranslateFrom.length === 0 || automatic.current === id) return;
    if ((html?.length ?? 0) > AUTOMATIC_LENGTH) return;
    const language = detectLanguage(plain, Object.keys(LANGUAGES));
    if (!language || language === to || !choice.alwaysTranslateFrom.includes(language)) return;
    automatic.current = id;
    void latest.current();
  }, [id, html, plain, to, choice]);
  useEffect(
    () => () => {
      tries.current += 1;
    },
    [],
  );

  return { available: canTranslate(), to, working, shown, original, showOriginal: setOriginal, start, clear };
}
