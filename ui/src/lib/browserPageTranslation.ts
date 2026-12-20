import { invoke } from "@tauri-apps/api/core";

import { createTranslatorCore, type PairTranslator, type TranslatorCore } from "../mail/common/translate/translator_core";

export type PageTranslationRequest =
  | { readonly op: "detect" }
  | { readonly op: "status" }
  | { readonly op: "translate"; readonly targetLang: string }
  | { readonly op: "restore" };

/** Why a page cannot be translated on-device. Never answered by a cloud call. */
export type PageTranslationUnavailableReason =
  | "engine" // this tab's engine exposes no on-device Translator API
  | "pair" // the engine has no model for this language pair
  | "model" // the engine offered a model download for the pair but could not create the translator
  | "unknown-source" // the page language could not be detected
  | "same-language";

export type PageTranslationSnapshot =
  | { readonly phase: "idle"; readonly sourceLang: string | null }
  | { readonly phase: "detecting" }
  | {
      readonly phase: "unavailable";
      readonly reason: PageTranslationUnavailableReason;
      readonly sourceLang: string | null;
      readonly targetLang: string | null;
    }
  | { readonly phase: "downloading"; readonly sourceLang: string; readonly targetLang: string; readonly progress: number | null }
  | { readonly phase: "translating"; readonly sourceLang: string; readonly targetLang: string; readonly done: number; readonly total: number }
  | { readonly phase: "translated"; readonly sourceLang: string; readonly targetLang: string; readonly total: number }
  | {
      readonly phase: "failed";
      readonly sourceLang: string | null;
      /** Part of the page is already translated, so "show original" has something to restore. */
      readonly restorable: boolean;
      /** The engine's own words, for diagnostics only; the bar never shows them as its text. */
      readonly message: string;
    };

/**
 * Self-contained: serialized into the page together with `createTranslatorCore` and run in the
 * tab's main frame. It only rewrites `Text.data`, so elements, listeners and layout structure
 * are untouched, and every original string is kept so "show original" restores it exactly.
 * Each call answers synchronously; detection and translation continue in the page and later
 * `status` calls report their progress.
 */
export function pageTranslationRuntime(freshCore: TranslatorCore, request: PageTranslationRequest): string {
  type Entry = { original: string; translated: string };
  type State = {
    core: TranslatorCore;
    snapshot: PageTranslationSnapshot;
    sourceLang: string | null;
    entries: Map<Text, Entry>;
    generation: number;
    /** Pairs whose translator the engine could not create in this document: never asked again. */
    unobtainable: Set<string>;
  };
  const KEY = "__ferryxPageTranslation";
  const SKIP =
    "script,style,noscript,textarea,code,pre,kbd,samp,template,svg,math,select,option," +
    '[contenteditable=""],[contenteditable="true"],[translate="no"],.notranslate';
  const host = globalThis as unknown as Record<string, State | undefined>;
  let state = host[KEY];
  if (!state) {
    state = {
      core: freshCore,
      snapshot: { phase: "idle", sourceLang: null },
      sourceLang: null,
      entries: new Map(),
      generation: 0,
      unobtainable: new Set(),
    };
    Object.defineProperty(host, KEY, { value: state, enumerable: false, configurable: true });
  }
  const s = state;
  const reply = () => JSON.stringify(s.snapshot);

  const textNodes = (): Text[] => {
    const root = document.body ?? document.documentElement;
    if (!root) return [];
    const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT, {
      acceptNode(node) {
        const text = node as Text;
        if (!/\p{L}/u.test(text.data)) return NodeFilter.FILTER_REJECT;
        return text.parentElement?.closest(SKIP) ? NodeFilter.FILTER_REJECT : NodeFilter.FILTER_ACCEPT;
      },
    });
    const nodes: Text[] = [];
    for (let node = walker.nextNode(); node; node = walker.nextNode()) nodes.push(node as Text);
    return nodes;
  };

  const restore = () => {
    for (const [node, entry] of s.entries) {
      if (node.data === entry.translated) node.data = entry.original;
    }
    s.entries.clear();
  };

  const detect = async (generation: number) => {
    // A bar opened while the page is still loading (a restored tab right after launch) would
    // sample a document with no body yet, or no element at all; detection waits for the parsed
    // document instead.
    if (document.readyState === "loading") {
      await new Promise<void>((resolve) => document.addEventListener("DOMContentLoaded", () => resolve(), { once: true }));
      if (generation !== s.generation) return;
    }
    const sample = textNodes().map((node) => node.data.trim()).join(" ").slice(0, 2000);
    const detected = (await s.core.detectLanguage(sample)) ?? s.core.normalizeLang(document.documentElement?.lang ?? "") ?? null;
    if (generation !== s.generation) return;
    s.sourceLang = detected;
    s.snapshot = detected
      ? { phase: "idle", sourceLang: detected }
      : { phase: "unavailable", reason: "unknown-source", sourceLang: null, targetLang: null };
  };

  const translatePage = async (generation: number, sourceLang: string, targetLang: string) => {
    const pair = `${sourceLang}->${targetLang}`;
    // A pair the engine already failed to create is answered without asking it again, so a
    // retry starts no second model download.
    if (s.unobtainable.has(pair)) {
      s.snapshot = { phase: "unavailable", reason: "model", sourceLang, targetLang };
      return;
    }
    const availability = await s.core.availability(sourceLang, targetLang);
    if (generation !== s.generation) return;
    if (availability === "unavailable") {
      s.snapshot = { phase: "unavailable", reason: "pair", sourceLang, targetLang };
      return;
    }
    if (availability !== "available") s.snapshot = { phase: "downloading", sourceLang, targetLang, progress: null };
    let translator: PairTranslator;
    try {
      translator = await s.core.pairTranslator(sourceLang, targetLang, (fraction) => {
        if (generation === s.generation && s.snapshot.phase === "downloading") {
          s.snapshot = { phase: "downloading", sourceLang, targetLang, progress: fraction };
        }
      });
    } catch {
      // The engine reported the pair as downloadable but could not create its translator (a
      // failed model download, or an engine whose translation service cannot load TranslateKit,
      // as the macOS engines up to 156.2.0-ferryx.2 under library validation): the pair is
      // unavailable here, a typed state rather than the engine's own message.
      s.unobtainable.add(pair);
      if (generation === s.generation) s.snapshot = { phase: "unavailable", reason: "model", sourceLang, targetLang };
      return;
    }
    const nodes = textNodes();
    let done = 0;
    for (const node of nodes) {
      if (generation !== s.generation) return;
      s.snapshot = { phase: "translating", sourceLang, targetLang, done, total: nodes.length };
      const match = /^(\s*)([\s\S]*?)(\s*)$/.exec(node.data);
      const text = match?.[2] ?? "";
      const translated = `${match?.[1] ?? ""}${await translator.translate(text)}${match?.[3] ?? ""}`;
      if (generation !== s.generation) return;
      if (node.isConnected && node.data.trim() === text) {
        s.entries.set(node, { original: node.data, translated });
        node.data = translated;
      }
      done += 1;
    }
    s.snapshot = { phase: "translated", sourceLang, targetLang, total: nodes.length };
  };

  const fail = (generation: number) => (error: unknown) => {
    if (generation !== s.generation) return;
    s.snapshot = {
      phase: "failed",
      sourceLang: s.sourceLang,
      restorable: s.entries.size > 0,
      message: error instanceof Error ? error.message : String(error),
    };
  };

  switch (request.op) {
    case "status":
      return reply();
    case "detect": {
      if (!s.core.isTranslatorAvailable()) {
        s.snapshot = { phase: "unavailable", reason: "engine", sourceLang: null, targetLang: null };
        return reply();
      }
      // A detection that found no language (or failed before translating anything) is tried
      // again: a later load end or a reopened bar must not keep that answer until a reload.
      const undetected =
        !s.sourceLang &&
        (s.snapshot.phase === "idle" ||
          (s.snapshot.phase === "unavailable" && s.snapshot.reason === "unknown-source") ||
          (s.snapshot.phase === "failed" && !s.snapshot.restorable));
      if (!undetected) return reply();
      const generation = ++s.generation;
      s.snapshot = { phase: "detecting" };
      void detect(generation).catch(fail(generation));
      return reply();
    }
    case "translate": {
      const generation = ++s.generation;
      restore();
      const targetLang = s.core.normalizeLang(request.targetLang) ?? null;
      const sourceLang = s.sourceLang;
      if (!s.core.isTranslatorAvailable()) {
        s.snapshot = { phase: "unavailable", reason: "engine", sourceLang, targetLang };
      } else if (!sourceLang || !targetLang) {
        s.snapshot = { phase: "unavailable", reason: "unknown-source", sourceLang, targetLang };
      } else if (sourceLang === targetLang) {
        s.snapshot = { phase: "unavailable", reason: "same-language", sourceLang, targetLang };
      } else {
        s.snapshot = { phase: "translating", sourceLang, targetLang, done: 0, total: 0 };
        void translatePage(generation, sourceLang, targetLang).catch(fail(generation));
      }
      return reply();
    }
    case "restore":
      s.generation += 1;
      restore();
      s.snapshot = { phase: "idle", sourceLang: s.sourceLang };
      return reply();
  }
}

export function pageTranslationScript(request: PageTranslationRequest): string {
  return `(${pageTranslationRuntime.toString()})((${createTranslatorCore.toString()})(globalThis),${JSON.stringify(request)})`;
}

export function runPageTranslation(browserId: string, request: PageTranslationRequest): Promise<PageTranslationSnapshot> {
  return invoke<PageTranslationSnapshot>("cmd_browser_page_translate", { browserId, script: pageTranslationScript(request) });
}
