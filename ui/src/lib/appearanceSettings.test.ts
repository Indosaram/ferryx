import { afterEach, describe, expect, it } from "vitest";

import {
  applyAppearanceSettings,
  DEFAULT_APPEARANCE_SETTINGS,
  loadAppearanceSettings,
  loadAppearanceSettingsState,
  resolveTerminalAppearance,
  type AppearanceTheme,
} from "./appearanceSettings";
import { APPEARANCE_SETTINGS_STORAGE_KEY } from "./storageKeys";
import type { ThemeDocumentV1 } from "./themeDocument";

function memoryStorage(): Storage {
  const values = new Map<string, string>();
  return {
    get length() { return values.size; },
    clear: () => values.clear(),
    getItem: (key) => values.get(key) ?? null,
    key: (index) => [...values.keys()][index] ?? null,
    removeItem: (key) => { values.delete(key); },
    setItem: (key, value) => { values.set(key, value); },
  };
}

describe("resolveTerminalAppearance", () => {
  it.each<[AppearanceTheme, boolean, "light" | "dark"]>([
    ["light", false, "light"],
    ["light", true, "light"],
    ["dark", false, "dark"],
    ["dark", true, "dark"],
    ["charcoal", false, "dark"],
    ["charcoal", true, "dark"],
    ["system", false, "dark"],
    ["system", true, "light"],
  ])("theme %s with prefersLight=%s resolves to %s", (theme, prefersLight, expected) => {
    expect(resolveTerminalAppearance(theme, prefersLight)).toBe(expected);
  });
});

describe("appearanceSettings legacy migration and ThemeFile CSS", () => {
  afterEach(() => {
    applyAppearanceSettings(DEFAULT_APPEARANCE_SETTINGS);
    document.documentElement.removeAttribute("data-theme");
    document.documentElement.removeAttribute("data-theme-preference");
    document.documentElement.removeAttribute("style");
  });

  it("ignores legacy accentColor, density, and customCss keys and sets no data-accent or data-density", () => {
    const storage = memoryStorage();
    storage.setItem(
      APPEARANCE_SETTINGS_STORAGE_KEY,
      JSON.stringify({
        theme: "dark",
        accentColor: "purple",
        density: "comfortable",
        customCss: "button { color: red }",
      }),
    );

    const loaded = loadAppearanceSettingsState(storage);
    expect(loaded.invalidThemes).toEqual([]);
    expect(loaded.settings).toEqual({
      ...DEFAULT_APPEARANCE_SETTINGS,
      theme: "dark",
    });
    expect(loadAppearanceSettings(storage)).toEqual(loaded.settings);
    expect("accentColor" in loaded.settings).toBe(false);
    expect("density" in loaded.settings).toBe(false);
    expect("customCss" in loaded.settings).toBe(false);

    applyAppearanceSettings(loaded.settings);
    expect(document.documentElement.dataset.theme).toBe("dark");
    expect(document.documentElement.hasAttribute("data-accent")).toBe(false);
    expect(document.documentElement.hasAttribute("data-density")).toBe(false);
    expect(document.querySelector("style[data-custom-theme-css]")).toBeNull();
  });

  it("continues applying a t3code theme document's own css field", () => {
    const scopedDoc: ThemeDocumentV1 = {
      version: 1,
      id: "t3-scoped-css",
      name: "Scoped theme",
      base: "dark",
      tokens: { "--background": "#111111" },
      css: ".message { color: #22c55e; }",
    };
    const appDoc: ThemeDocumentV1 = {
      version: 1,
      id: "t3-app-css",
      name: "App theme",
      base: "dark",
      tokens: { "--background": "#101010" },
      css: ":root { --custom-app-marker: 1; }",
      cssScope: "app",
    };

    applyAppearanceSettings({
      ...DEFAULT_APPEARANCE_SETTINGS,
      customThemes: [scopedDoc],
      activeCustomThemeId: scopedDoc.id,
    });
    expect(document.querySelector("style[data-custom-theme-css]")?.textContent).toContain("#22c55e");

    applyAppearanceSettings({
      ...DEFAULT_APPEARANCE_SETTINGS,
      customThemes: [appDoc],
      activeCustomThemeId: appDoc.id,
    });
    expect(document.querySelector("style[data-custom-theme-css]")).toBeNull();
    const appCss = document.querySelector("style[data-ferryx-app-theme-css]")?.textContent
      ?? document.adoptedStyleSheets.flatMap((sheet) => [...sheet.cssRules].map((rule) => rule.cssText)).join("\n");
    expect(appCss).toContain("--custom-app-marker");
  });
});
