import { act, cleanup, renderHook } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import {
  _resetNativeOsThemeForTest, applyAppearanceSettings, clearThemeDraftPreview,
  DEFAULT_APPEARANCE_SETTINGS, getThemeDraftPreview, loadAppearanceSettings,
  resolveActiveThemeChoice, resolveThemeDocumentById, resolveTerminalAppearance,
  saveAppearanceSettings, setPublishedEnvironmentThemes, setThemeDraftPreview,
  useResolvedTheme, type AppearanceTheme,
} from "./appearanceSettings";
import { cycleAppearanceTheme } from "./appearanceCommands";
import { CURATED_THEMES, parseT3ThemeFile, themeDefinitionToDocument } from "./themePalettes";

function appleFrost() {
  const parsed = parseT3ThemeFile({ version: 1, id: "apple-frost", name: "Apple Frost", appearance: "light",
    colors: { canvas: "#ffffff" }, variants: { dark: { canvas: "#101010" } } });
  if (!parsed.ok) throw new Error(JSON.stringify(parsed.errors));
  return parsed.doc;
}

afterEach(() => {
  cleanup();
  localStorage.clear();
  _resetNativeOsThemeForTest();
  applyAppearanceSettings(DEFAULT_APPEARANCE_SETTINGS);
  vi.unstubAllGlobals();
});

describe("effective appearance consumers", () => {
  it("migrates raw legacy charcoal, accent and CSS without exposing deprecated fields", () => {
    localStorage.setItem("ferryx.settings.appearance", JSON.stringify({
      theme: "charcoal", accentColor: "rose", density: "comfortable", customCss: ".old {}", renderMath: false,
    }));
    expect(loadAppearanceSettings().theme).toBe("dark");
    for (const field of ["accentColor", "density", "customCss", "renderMath"]) {
      expect(loadAppearanceSettings()).not.toHaveProperty(field);
      expect(JSON.parse(localStorage.getItem("ferryx.settings.appearance")!)).not.toHaveProperty(field);
    }
  });
  it.each(["light", "dark", "system"] as const)("follows apple-frost variants in %s mode", theme => {
    vi.stubGlobal("matchMedia", () => ({ matches: false }));
    const choice = resolveActiveThemeChoice({ ...DEFAULT_APPEARANCE_SETTINGS, theme,
      customThemes: [appleFrost()], activeCustomThemeId: "apple-frost" });
    expect(choice.appearance).toBe(theme === "light" ? "light" : "dark");
  });

  it("does not let custom or published documents shadow curated or built-in ids", () => {
    const shadow = { ...appleFrost(), id: "grove" };
    setPublishedEnvironmentThemes([{ doc: shadow, hasBackground: false }]);
    expect(resolveThemeDocumentById("grove", [shadow])).toEqual(themeDefinitionToDocument(CURATED_THEMES[1]));
    expect(resolveThemeDocumentById("dark", [{ ...shadow, id: "dark" }])).toBeNull();
    const published = { ...appleFrost(), name: "Published" };
    setPublishedEnvironmentThemes([{ doc: published, hasBackground: false }]);
    expect(resolveThemeDocumentById("apple-frost", [appleFrost()])).toBe(published);
  });

  it("updates the browser scheme for settings, preview rollback, OS and environment changes", () => {
    const media = Object.assign(new EventTarget(), { matches: false });
    vi.stubGlobal("matchMedia", () => media);
    saveAppearanceSettings({ theme: "dark", customThemes: [appleFrost()], activeCustomThemeId: "apple-frost" });
    const { result } = renderHook(() => useResolvedTheme());
    expect(result.current).toBe("dark");
    act(() => setThemeDraftPreview(appleFrost(), "light"));
    expect(result.current).toBe("light");
    act(() => clearThemeDraftPreview());
    expect(result.current).toBe("dark");
    act(() => saveAppearanceSettings({ theme: "system" }));
    act(() => { media.matches = true; media.dispatchEvent(new Event("change")); });
    expect(result.current).toBe("light");
    act(() => setPublishedEnvironmentThemes([{ doc: { ...appleFrost(), appearance: "dark", variants: undefined }, hasBackground: false }]));
    expect(result.current).toBe("dark");
    act(() => setPublishedEnvironmentThemes([]));
    expect(result.current).toBe("light");
  });

  it("preserves an explicit built-in argument without an active document", () => {
    saveAppearanceSettings({ theme: "dark" });
    const { result, rerender } = renderHook(({ theme }) => useResolvedTheme(theme), { initialProps: { theme: "light" as AppearanceTheme } });
    expect(result.current).toBe("light");
    rerender({ theme: "dark" });
    expect(result.current).toBe("dark");
  });

  it("clears stale halves, preview and legacy DOM attributes when cycling", () => {
    const settings = saveAppearanceSettings({ theme: "dark", customThemes: [appleFrost()],
      activeCustomThemeId: "apple-frost", themeHalves: { dark: "grove" } });
    setThemeDraftPreview(appleFrost(), "dark");
    document.documentElement.dataset.accent = "rose";
    document.documentElement.dataset.density = "comfortable";
    expect(cycleAppearanceTheme(settings, saveAppearanceSettings)).toBe("light");
    expect(loadAppearanceSettings()).toMatchObject({ theme: "light", activeCustomThemeId: null });
    expect(loadAppearanceSettings().themeHalves).toBeUndefined();
    expect(getThemeDraftPreview()).toBeNull();
    expect(document.documentElement.dataset.accent).toBeUndefined();
    expect(document.documentElement.dataset.density).toBeUndefined();
    expect(document.documentElement.style.colorScheme).toBe("light");
    expect(cycleAppearanceTheme(loadAppearanceSettings(), saveAppearanceSettings)).toBe("system");
    expect(cycleAppearanceTheme(loadAppearanceSettings(), saveAppearanceSettings)).toBe("dark");
  });
});

describe("appearance ownership", () => {
  it("dismissing the legacy CSS notice keeps environment ownership", () => {
    localStorage.setItem("ferryx.settings.appearance", JSON.stringify({
      theme: "light", appearanceSource: "environment", legacyCssDropped: true,
    }));
    const next = saveAppearanceSettings({ legacyCssDropped: false });
    expect(next.appearanceSource).toBe("environment");
    expect(next.legacyCssDropped).toBeUndefined();
    expect(loadAppearanceSettings()).toMatchObject({ theme: "light", appearanceSource: "environment" });
  });

  it("dismissing the legacy CSS notice leaves unowned settings unowned", () => {
    localStorage.setItem("ferryx.settings.appearance", JSON.stringify({ theme: "dark", legacyCssDropped: true }));
    expect(saveAppearanceSettings({ legacyCssDropped: false }).appearanceSource).toBeUndefined();
    expect(loadAppearanceSettings().appearanceSource).toBeUndefined();
  });

  it("an appearance change still claims user ownership", () => {
    localStorage.setItem("ferryx.settings.appearance", JSON.stringify({ theme: "light", appearanceSource: "environment" }));
    expect(saveAppearanceSettings({ theme: "dark" }).appearanceSource).toBe("user");
  });
});

describe("resolveTerminalAppearance", () => {
  it.each<[AppearanceTheme, boolean, "light" | "dark"]>([
    ["light", false, "light"],
    ["light", true, "light"],
    ["dark", false, "dark"],
    ["dark", true, "dark"],
    ["system", false, "dark"],
    ["system", true, "light"],
  ])("theme %s with prefersLight=%s resolves to %s", (theme, prefersLight, expected) => {
    expect(resolveTerminalAppearance(theme, prefersLight)).toBe(expected);
  });
});
