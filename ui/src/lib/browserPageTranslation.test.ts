import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { pageTranslationScript, type PageTranslationRequest, type PageTranslationSnapshot } from "./browserPageTranslation";

const STATE_KEY = "__ferryxPageTranslation";

type FakeEngine = {
  availability: string;
  detected: string;
  monitors: EventTarget[];
  creates: number;
  release: () => void;
};

function installEngine(availability: string, detected = "de", createError?: string): FakeEngine {
  let release = () => {};
  const ready = new Promise<void>((resolve) => {
    release = resolve;
  });
  const engine: FakeEngine = { availability, detected, monitors: [], creates: 0, release };
  if (availability === "available") engine.release();
  vi.stubGlobal("Translator", {
    availability: async () => engine.availability,
    create: async (opts: { targetLanguage: string; monitor?: (m: EventTarget) => void }) => {
      engine.creates += 1;
      if (createError) throw new DOMException(createError, "NotSupportedError");
      const monitor = new EventTarget();
      engine.monitors.push(monitor);
      opts.monitor?.(monitor);
      await ready;
      return { translate: async (text: string) => `${opts.targetLanguage.toUpperCase()}:${text}` };
    },
  });
  vi.stubGlobal("LanguageDetector", {
    create: async () => ({ detect: async () => [{ detectedLanguage: engine.detected, confidence: 0.9 }] }),
  });
  return engine;
}

/** Runs the exact script the tab receives, in this document's global scope. */
function runInPage(request: PageTranslationRequest): PageTranslationSnapshot {
  const indirectEval = eval;
  return JSON.parse(indirectEval(pageTranslationScript(request)) as string) as PageTranslationSnapshot;
}

async function settle(phase: PageTranslationSnapshot["phase"]): Promise<PageTranslationSnapshot> {
  let snapshot = runInPage({ op: "status" });
  await vi.waitFor(() => {
    snapshot = runInPage({ op: "status" });
    expect(snapshot.phase).toBe(phase);
  });
  return snapshot;
}

describe("page translation content script", () => {
  let fetchSpy: ReturnType<typeof vi.fn>;
  let xhrOpenSpy: ReturnType<typeof vi.fn>;

  /** The page made no HTTP request of its own: translation runs on the engine's local model. */
  const expectNoNetwork = () => {
    expect(fetchSpy).not.toHaveBeenCalled();
    expect(xhrOpenSpy).not.toHaveBeenCalled();
  };

  beforeEach(() => {
    fetchSpy = vi.fn();
    vi.stubGlobal("fetch", fetchSpy);
    xhrOpenSpy = vi.fn();
    vi.stubGlobal(
      "XMLHttpRequest",
      class {
        open = xhrOpenSpy;
        send = vi.fn();
      },
    );
    document.body.innerHTML = `
      <article>
        <h1 id="title">Guten Tag</h1>
        <p>Ein <a id="link" href="#x">kurzer</a> Satz.</p>
        <code>const x = 1</code>
        <p class="notranslate">Markenname</p>
        <script>var skipped = "nicht";</script>
      </article>`;
  });

  afterEach(() => {
    Reflect.deleteProperty(globalThis, STATE_KEY);
    vi.unstubAllGlobals();
    document.body.innerHTML = "";
  });

  it("translates text nodes in place and shows the original again, keeping elements and handlers", async () => {
    installEngine("available");
    const link = document.getElementById("link");
    const onClick = vi.fn();
    link?.addEventListener("click", onClick);

    runInPage({ op: "detect" });
    expect(await settle("idle")).toEqual({ phase: "idle", sourceLang: "de" });
    runInPage({ op: "translate", targetLang: "en" });
    expect(await settle("translated")).toMatchObject({ phase: "translated", sourceLang: "de", targetLang: "en" });

    expect(document.getElementById("title")?.textContent).toBe("EN:Guten Tag");
    expect(document.getElementById("link")).toBe(link);
    expect(link?.textContent).toBe("EN:kurzer");
    expect(document.querySelector("code")?.textContent).toBe("const x = 1");
    expect(document.querySelector(".notranslate")?.textContent).toBe("Markenname");
    expect(document.querySelector("script")?.textContent).toBe('var skipped = "nicht";');
    link?.dispatchEvent(new MouseEvent("click", { bubbles: true }));
    expect(onClick).toHaveBeenCalledTimes(1);

    expect(runInPage({ op: "restore" })).toEqual({ phase: "idle", sourceLang: "de" });
    expect(document.getElementById("title")?.textContent).toBe("Guten Tag");
    expect(document.querySelector("p")?.textContent).toBe("Ein kurzer Satz.");
    expectNoNetwork();
  });

  it("answers an unsupported pair with the typed unavailable state and no network call", async () => {
    installEngine("unavailable");
    runInPage({ op: "detect" });
    await settle("idle");

    runInPage({ op: "translate", targetLang: "hi" });

    expect(await settle("unavailable")).toEqual({ phase: "unavailable", reason: "pair", sourceLang: "de", targetLang: "hi" });
    expect(document.getElementById("title")?.textContent).toBe("Guten Tag");
    expectNoNetwork();
  });

  it("reports model download progress for a downloadable pair, then translates", async () => {
    const engine = installEngine("downloadable");
    runInPage({ op: "detect" });
    await settle("idle");

    runInPage({ op: "translate", targetLang: "ko" });
    expect(await settle("downloading")).toMatchObject({ phase: "downloading", progress: null });
    await vi.waitFor(() => expect(engine.monitors).toHaveLength(1));
    engine.monitors[0]?.dispatchEvent(Object.assign(new Event("downloadprogress"), { loaded: 0.5 }));

    expect(runInPage({ op: "status" })).toEqual({ phase: "downloading", sourceLang: "de", targetLang: "ko", progress: 0.5 });
    engine.release();
    await settle("translated");
    expect(document.getElementById("title")?.textContent).toBe("KO:Guten Tag");
    // The engine fetches the model itself (component updater); the page never does.
    expectNoNetwork();
  });

  it("answers a downloadable pair the engine cannot create with the typed model state, and never asks again", async () => {
    const engine = installEngine("downloadable", "de", "Unable to create translator for the given source and target language.");
    runInPage({ op: "detect" });
    await settle("idle");

    runInPage({ op: "translate", targetLang: "en" });
    expect(await settle("unavailable")).toEqual({ phase: "unavailable", reason: "model", sourceLang: "de", targetLang: "en" });
    expect(engine.creates).toBe(1);

    runInPage({ op: "translate", targetLang: "en" });
    expect(await settle("unavailable")).toEqual({ phase: "unavailable", reason: "model", sourceLang: "de", targetLang: "en" });
    expect(engine.creates).toBe(1);
    expect(document.getElementById("title")?.textContent).toBe("Guten Tag");
    expectNoNetwork();
  });

  it("says the engine cannot translate when the tab has no on-device Translator API", () => {
    expect(runInPage({ op: "detect" })).toEqual({ phase: "unavailable", reason: "engine", sourceLang: null, targetLang: null });
    expectNoNetwork();
  });

  it("waits for the parsed document when detection starts while the page is still loading", async () => {
    // Windows GUI QA r4 (todo 34): a bar opened on a restored tab still loading sampled a
    // document with no element yet, createTreeWalker threw, and the tab stayed undetectable.
    installEngine("available");
    const html = document.documentElement;
    let readyState: DocumentReadyState = "loading";
    Object.defineProperty(document, "readyState", { configurable: true, get: () => readyState });
    document.removeChild(html);
    try {
      expect(runInPage({ op: "detect" })).toEqual({ phase: "detecting" });
      await Promise.resolve();
      expect(runInPage({ op: "status" })).toEqual({ phase: "detecting" });

      document.appendChild(html);
      readyState = "interactive";
      document.dispatchEvent(new Event("DOMContentLoaded"));

      expect(await settle("idle")).toEqual({ phase: "idle", sourceLang: "de" });
    } finally {
      if (!html.isConnected) document.appendChild(html);
      Reflect.deleteProperty(document, "readyState");
    }
  });

  it("detects again after a detection that found no language, instead of keeping it until a reload", async () => {
    const engine = installEngine("available", "und");
    runInPage({ op: "detect" });
    expect(await settle("unavailable")).toEqual({ phase: "unavailable", reason: "unknown-source", sourceLang: null, targetLang: null });

    engine.detected = "de";
    runInPage({ op: "detect" });

    expect(await settle("idle")).toEqual({ phase: "idle", sourceLang: "de" });
  });

  it("refuses a target that is already the page language", async () => {
    installEngine("available");
    runInPage({ op: "detect" });
    await settle("idle");

    expect(runInPage({ op: "translate", targetLang: "de-AT" })).toMatchObject({ phase: "unavailable", reason: "same-language" });
  });
});
