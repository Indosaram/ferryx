// Copyright 2026 Maho Browser. All rights reserved.

// Single on-device translation backend (built-in Translator / LanguageDetector).
// No cloud, no API key, no fallback by design: an unsupported pair returns
// "unavailable" and callers surface that state instead of routing elsewhere.
// DOM-free and dependency-free so both the Mail bundle and the injected
// page-translation content script can use it: `createTranslatorCore` refers to
// nothing outside its own body, so the content script serializes it with
// `Function.prototype.toString` and builds the same core inside the page.

export type TranslatorAvailability =
  | "unavailable"
  | "downloadable"
  | "downloading"
  | "available";

export type DownloadProgress = (fraction: number) => void;

export interface PairTranslator {
  translate(text: string): Promise<string>;
}

export interface TranslatorCore {
  isTranslatorAvailable(): boolean;
  normalizeLang(code?: string): string | undefined;
  availability(sourceLang: string, targetLang: string): Promise<TranslatorAvailability>;
  detectLanguage(text: string): Promise<string | null>;
  /** A translator for one explicit pair (no per-call detection); cached per pair. */
  pairTranslator(sourceLang: string, targetLang: string, onProgress?: DownloadProgress): Promise<PairTranslator>;
  translate(text: string, targetLang: string, sourceLang?: string, onProgress?: DownloadProgress): Promise<string>;
  translateSegments(
    segments: string[],
    targetLang: string,
    sourceLang?: string,
    onProgress?: DownloadProgress,
  ): Promise<string[]>;
}

/** Self-contained: serialized into pages by the browser page-translation script. */
export function createTranslatorCore(scope: typeof globalThis): TranslatorCore {
  interface TranslatorFactory {
    availability(opts: { sourceLanguage: string; targetLanguage: string }): Promise<string>;
    create(opts: {
      sourceLanguage: string;
      targetLanguage: string;
      monitor?: (m: EventTarget) => void;
    }): Promise<PairTranslator>;
  }
  interface LanguageDetectorInstance {
    detect(text: string): Promise<Array<{ detectedLanguage: string; confidence: number }>>;
  }
  interface LanguageDetectorFactory {
    create(opts?: { monitor?: (m: EventTarget) => void }): Promise<LanguageDetectorInstance>;
  }

  const AVAILABILITY_STATES = ["unavailable", "downloadable", "downloading", "available"];
  const DETECT_TIMEOUT_MS = 4000;
  const translatorCache = new Map<string, Promise<PairTranslator>>();
  let detectorInst: Promise<LanguageDetectorInstance> | null = null;

  const translatorApi = (): TranslatorFactory | null => {
    const t = (scope as unknown as { Translator?: TranslatorFactory }).Translator;
    return t && typeof t.create === "function" ? t : null;
  };

  const detectorApi = (): LanguageDetectorFactory | null => {
    const d = (scope as unknown as { LanguageDetector?: LanguageDetectorFactory }).LanguageDetector;
    return d && typeof d.create === "function" ? d : null;
  };

  const normalizeLang = (code?: string): string | undefined => {
    if (!code) return undefined;
    return code.split("-")[0]?.toLowerCase();
  };

  const availability = async (sourceLang: string, targetLang: string): Promise<TranslatorAvailability> => {
    const api = translatorApi();
    const source = normalizeLang(sourceLang);
    const target = normalizeLang(targetLang);
    if (!api || !source || !target) return "unavailable";
    try {
      const a = await api.availability({ sourceLanguage: source, targetLanguage: target });
      return AVAILABILITY_STATES.includes(a) ? (a as TranslatorAvailability) : "unavailable";
    } catch {
      return "unavailable";
    }
  };

  const getTranslator = (
    sourceLanguage: string,
    targetLanguage: string,
    onProgress?: DownloadProgress,
  ): Promise<PairTranslator> => {
    const key = `${sourceLanguage}->${targetLanguage}`;
    let inst = translatorCache.get(key);
    if (!inst) {
      const api = translatorApi();
      if (!api) return Promise.reject(new Error("Translator API unavailable"));
      inst = api.create({
        sourceLanguage,
        targetLanguage,
        monitor(m: EventTarget) {
          if (!onProgress) return;
          m.addEventListener("downloadprogress", (e: Event) => {
            const loaded = (e as unknown as { loaded?: number }).loaded;
            if (typeof loaded === "number") onProgress(loaded);
          });
        },
      });
      translatorCache.set(key, inst);
      void inst.catch(() => translatorCache.delete(key));
    }
    return inst;
  };

  const withTimeout = <T,>(promise: Promise<T>, ms: number): Promise<T | null> => {
    let timer: ReturnType<typeof setTimeout>;
    const timeout = new Promise<null>((resolve) => {
      timer = setTimeout(() => resolve(null), ms);
    });
    return Promise.race([promise.finally(() => clearTimeout(timer)), timeout]);
  };

  const detectLanguage = async (text: string): Promise<string | null> => {
    const api = detectorApi();
    if (!api) return null;
    try {
      if (!detectorInst) detectorInst = api.create();
      const detector = await withTimeout(detectorInst, DETECT_TIMEOUT_MS);
      if (!detector) return null;
      const results = await withTimeout(detector.detect(text.slice(0, 2000)), DETECT_TIMEOUT_MS);
      const top = results && results[0];
      if (top && top.confidence >= 0.5 && top.detectedLanguage && top.detectedLanguage !== "und") {
        return normalizeLang(top.detectedLanguage) ?? null;
      }
    } catch {
      detectorInst = null;
    }
    return null;
  };

  const resolveSource = async (sample: string, sourceLang?: string): Promise<string> => {
    const detected = await detectLanguage(sample);
    return detected ?? normalizeLang(sourceLang) ?? "en";
  };

  const pairTranslator = (
    sourceLang: string,
    targetLang: string,
    onProgress?: DownloadProgress,
  ): Promise<PairTranslator> => {
    const source = normalizeLang(sourceLang);
    const target = normalizeLang(targetLang);
    if (!source || !target) return Promise.reject(new Error("Missing translation language"));
    return getTranslator(source, target, onProgress);
  };

  const translate = async (
    text: string,
    targetLang: string,
    sourceLang?: string,
    onProgress?: DownloadProgress,
  ): Promise<string> => {
    if (!text.trim()) return text;
    const target = normalizeLang(targetLang);
    if (!target) throw new Error("Missing target language");
    const source = await resolveSource(text, sourceLang);
    if (source === target) return text;
    const translator = await getTranslator(source, target, onProgress);
    return translator.translate(text);
  };

  const translateSegments = async (
    segments: string[],
    targetLang: string,
    sourceLang?: string,
    onProgress?: DownloadProgress,
  ): Promise<string[]> => {
    const target = normalizeLang(targetLang);
    if (!target) throw new Error("Missing target language");
    const sample = segments.find((s) => s.trim()) ?? "";
    const source = await resolveSource(sample, sourceLang);
    if (source === target) return segments;
    const translator = await getTranslator(source, target, onProgress);
    const out: string[] = [];
    for (const seg of segments) {
      out.push(seg.trim() ? await translator.translate(seg) : seg);
    }
    return out;
  };

  return {
    isTranslatorAvailable: () => translatorApi() !== null,
    normalizeLang,
    availability,
    detectLanguage,
    pairTranslator,
    translate,
    translateSegments,
  };
}

const core = createTranslatorCore(globalThis);

export const isTranslatorAvailable = core.isTranslatorAvailable;
export const normalizeLang = core.normalizeLang;
export const availability = core.availability;
export const detectLanguage = core.detectLanguage;
export const pairTranslator = core.pairTranslator;
export const translate = core.translate;
export const translateSegments = core.translateSegments;
