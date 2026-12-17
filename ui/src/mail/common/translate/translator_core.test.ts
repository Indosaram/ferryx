import { afterEach, describe, expect, it, vi } from "vitest";

import { createTranslatorCore } from "./translator_core";

type Availability = string | Error;

function fakeScope(options: { availability?: Availability; withTranslator?: boolean } = {}) {
  const monitors: EventTarget[] = [];
  const created: Array<{ sourceLanguage: string; targetLanguage: string }> = [];
  const Translator = {
    availability: vi.fn(async () => {
      if (options.availability instanceof Error) throw options.availability;
      return options.availability ?? "available";
    }),
    create: vi.fn(async (opts: { sourceLanguage: string; targetLanguage: string; monitor?: (m: EventTarget) => void }) => {
      created.push({ sourceLanguage: opts.sourceLanguage, targetLanguage: opts.targetLanguage });
      const monitor = new EventTarget();
      monitors.push(monitor);
      opts.monitor?.(monitor);
      return { translate: async (text: string) => `[${opts.targetLanguage}] ${text}` };
    }),
  };
  const scope = (options.withTranslator === false ? {} : { Translator }) as unknown as typeof globalThis;
  return { scope, Translator, monitors, created };
}

describe("translator_core availability", () => {
  afterEach(() => vi.unstubAllGlobals());

  it("is unavailable, without asking anything, when the engine has no Translator API", async () => {
    const { scope } = fakeScope({ withTranslator: false });
    const core = createTranslatorCore(scope);

    expect(core.isTranslatorAvailable()).toBe(false);
    expect(await core.availability("de", "en")).toBe("unavailable");
  });

  it.each(["unavailable", "downloadable", "downloading", "available"])("reports the engine's %s state for a pair", async (state) => {
    const { scope, Translator } = fakeScope({ availability: state });
    const core = createTranslatorCore(scope);

    expect(await core.availability("de-DE", "ko")).toBe(state);
    expect(Translator.availability).toHaveBeenCalledWith({ sourceLanguage: "de", targetLanguage: "ko" });
  });

  it("treats an unknown or failing availability answer as unavailable", async () => {
    expect(await createTranslatorCore(fakeScope({ availability: "maybe" }).scope).availability("de", "en")).toBe("unavailable");
    expect(await createTranslatorCore(fakeScope({ availability: new Error("blocked") }).scope).availability("de", "en")).toBe("unavailable");
  });

  it("reports model download progress for an explicit pair and never touches the network", async () => {
    const fetchSpy = vi.fn();
    vi.stubGlobal("fetch", fetchSpy);
    const { scope, monitors, created } = fakeScope({ availability: "downloadable" });
    const core = createTranslatorCore(scope);
    const progress: number[] = [];

    const translator = await core.pairTranslator("ja", "en", (fraction) => progress.push(fraction));
    monitors[0]?.dispatchEvent(Object.assign(new Event("downloadprogress"), { loaded: 0.25 }));
    monitors[0]?.dispatchEvent(Object.assign(new Event("downloadprogress"), { loaded: 1 }));

    expect(created).toEqual([{ sourceLanguage: "ja", targetLanguage: "en" }]);
    expect(progress).toEqual([0.25, 1]);
    expect(await translator.translate("こんにちは")).toBe("[en] こんにちは");
    expect(fetchSpy).not.toHaveBeenCalled();
  });

  it("is serializable: the core rebuilt from its source behaves the same", async () => {
    const { scope } = fakeScope({ availability: "downloading" });
    const rebuilt = new Function(`return (${createTranslatorCore.toString()})`)() as typeof createTranslatorCore;

    expect(await rebuilt(scope).availability("fr", "en")).toBe("downloading");
  });
});
