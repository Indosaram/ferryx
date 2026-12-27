import { afterEach, beforeEach, describe, expect, it } from "vitest";

import {
  _resetNativeOsThemeForTest,
  applyAppearanceSettings,
  clearThemeDraftPreview,
  DEFAULT_APPEARANCE_SETTINGS,
  loadAppearanceSettings,
  resolveActiveTerminalPalette,
  resolveActiveThemeChoice,
  saveAppearanceSettings,
  setPublishedEnvironmentThemes,
  setThemeDraftPreview,
} from "./appearanceSettings";
import { applyAppThemeCss, clearAppThemeCss, themeCssLoadsRemoteFiles, themeCssValueFetches } from "./themeCss";
import { parseThemeColor, parseThemeDocument, parseLegacyThemeDocument } from "./themeDocument";
import {
  APP_THEME_VARIABLES,
  buildThemePreviewGradient,
  contrastRatio,
  createVividThemeColors,
  CURATED_THEMES,
  getDefaultThemeColors,
  getThemeColorsForMode,
  resolveDocumentRoles,
  themeColorsToTerminalPalette,
  themeIdFromName,
  themeTokensWithCompanions,
  toCanonicalThemeColor,
  THEME_COLOR_ROLES,
  RESERVED_THEME_IDS,
  parseColorToRgb,
  parseT3ThemeFile,
  previewColorsOf,
  serializeToT3ThemeFile,
  themeColorsToFerryxTokens,
  themeDefinitionToDocument,
} from "./themePalettes";
import {
  _resetThemeBackgroundStoreForTest,
  deleteThemeBackground,
  loadThemeBackgroundUrl,
  saveThemeBackground,
} from "./themeBackgroundStore";
import { parseAnyThemeImport } from "./vscodeThemeImport";

afterEach(() => {
  localStorage.clear();
  _resetNativeOsThemeForTest();
  clearAppThemeCss();
  applyAppearanceSettings(DEFAULT_APPEARANCE_SETTINGS);
  document.documentElement.removeAttribute("style");
});

describe("T3 Code OKLCH palette engine & curated themes", () => {
  it("derives readable dark and light palettes from canvas + accent seeds", () => {
    for (const [appearance, canvas, accent] of [
      ["dark", "#1a1b26", "#7aa2f7"],
      ["light", "#faf8fb", "#a84370"],
    ] as const) {
      const colors = createVividThemeColors(appearance, canvas, accent);
      const canvasRgb = parseColorToRgb(colors.canvas)!;
      const textRgb = parseColorToRgb(colors.text)!;
      const accentRgb = parseColorToRgb(colors.accent)!;
      const accentFgRgb = parseColorToRgb(colors.accentForeground)!;
      expect(contrastRatio(textRgb, canvasRgb)).toBeGreaterThanOrEqual(7);
      expect(contrastRatio(accentFgRgb, accentRgb)).toBeGreaterThanOrEqual(4.5);

      const doc = parseThemeDocument({
        version: 1,
        id: `vivid-${appearance}`,
        name: `Vivid ${appearance}`,
        appearance,
        colors,
      });
      expect(doc.ok).toBe(true);
    }
  });

  it("ships all 5 curated T3 Code themes with light & dark variants and valid tokens", () => {
    expect(CURATED_THEMES.map((t) => t.id)).toEqual(["t3-chat", "grove", "ocean", "ember", "iris"]);
    for (const theme of CURATED_THEMES) {
      const doc = themeDefinitionToDocument(theme);
      expect(parseThemeDocument(doc).ok).toBe(true);
      expect(doc.variants?.dark || doc.variants?.light).toBeDefined();
      const grad = buildThemePreviewGradient(previewColorsOf(theme.colors, theme.appearance), theme.appearance);
      expect(grad).toContain("radial-gradient");
    }
  });

  it("imports T3 Code shorthand, T3 Code full v1, and VS Code JSONC themes seamlessly", () => {
    const shorthand = parseAnyThemeImport(
      JSON.stringify({
        name: "Nightfall",
        appearance: "dark",
        canvas: "#1a1b26",
        accent: "#7aa2f7",
        colors: { error: "#f7768e" },
        css: '[data-slot="sidebar"] { backdrop-filter: blur(8px); }',
      }),
    );
    expect(shorthand.ok).toBe(true);
    if (!shorthand.ok) return;
    expect(shorthand.format).toBe("t3code");
    expect(shorthand.doc.id).toBe("nightfall");
    expect(shorthand.doc.css).toContain("backdrop-filter");

    const exported = serializeToT3ThemeFile(shorthand.doc);
    const reimported = parseT3ThemeFile(JSON.parse(exported));
    expect(reimported.ok).toBe(true);

    const vscodeJsonc = `{
      // Tokyo Night comment
      "name": "tokyo-night-storm",
      "type": "dark",
      "colors": {
        "editor.background": "#24283b",
        "editor.foreground": "#c0caf5",
        "button.background": "#7aa2f7",
        "sideBar.background": "#1f2335",
        "terminal.background": "#1f2335",
        "panel.border": "#1d202f80",
      },
    }`;
    const vsc = parseAnyThemeImport(vscodeJsonc);
    expect(vsc.ok).toBe(true);
    if (!vsc.ok) return;
    expect(vsc.format).toBe("vscode");
    expect(vsc.doc.name).toBe("Tokyo Night Storm");
    expect(vsc.doc.appearance).toBe("dark");
    expect(vsc.doc.colors.canvas).toBe("#24283b");
    expect(vsc.doc.colors.terminalBackground).toBe("#1f2335");
  });
});

describe("App-wide CSS sanitizer & appearance runtime parity fixes", () => {
  it("detects and strips remote CSS fetches while keeping data: URLs and app-wide rules", () => {
    expect(themeCssValueFetches('url("https://evil.example/a.png")')).toBe(true);
    expect(themeCssValueFetches("image-set('https://evil.example/a.png' 1x)")).toBe(true);
    expect(themeCssValueFetches('url("data:image/png;base64,AAAA")')).toBe(false);
    expect(themeCssValueFetches("url(#clip)")).toBe(false);
    expect(themeCssLoadsRemoteFiles('@import url("https://evil.example/x.css");')).toBe(true);
    expect(themeCssLoadsRemoteFiles('[data-slot="sidebar"] { opacity: 0.9 !important; }')).toBe(false);

    applyAppThemeCss(
      '@import url("https://evil.example/x.css"); .dark [data-slot="sidebar"] { background: url("https://evil.example/bg.png"); color: rgb(1, 2, 3) !important; }',
    );
    const styleEl = document.querySelector("style[data-ferryx-app-theme-css]");
    if (styleEl) {
      expect(styleEl.textContent).not.toContain("evil.example");
      expect(styleEl.textContent).toContain("color: rgb(1, 2, 3) !important");
    }
    clearAppThemeCss();
    expect(document.querySelector("style[data-ferryx-app-theme-css]")).toBeNull();
  });

  it("updates border/input alpha tokens and mirrors tokens for .remote-app-root, restoring cleanly", () => {
    const doc = themeDefinitionToDocument(CURATED_THEMES[0]);
    saveAppearanceSettings({ customThemes: [doc], activeCustomThemeId: doc.id });
    applyAppearanceSettings(loadAppearanceSettings());

    expect(document.documentElement.style.getPropertyValue("--border-alpha")).toBe("1");
    expect(document.documentElement.style.getPropertyValue("--input-alpha")).toBe("1");
    const mirror = document.querySelector("style[data-custom-theme-remote-mirror]");
    expect(mirror?.textContent).toContain(".remote-app-root");
    expect(mirror?.textContent).toContain("--background:");

    applyAppearanceSettings(DEFAULT_APPEARANCE_SETTINGS);
    expect(document.documentElement.style.getPropertyValue("--border-alpha")).toBe("");
    expect(document.querySelector("style[data-custom-theme-remote-mirror]")).toBeNull();
  });

  it("applies AA-readable destructive and muted popover tokens for ocean dark/light while keeping --app-theme-error-foreground intact", () => {
    const ocean = themeDefinitionToDocument(CURATED_THEMES.find((theme) => theme.id === "ocean")!);
    for (const mode of ["dark", "light"] as const) {
      saveAppearanceSettings({ theme: mode, customThemes: [], activeCustomThemeId: ocean.id });
      applyAppearanceSettings(loadAppearanceSettings());

      const rootStyle = document.documentElement.style;
      const destBg = parseColorToRgb(rootStyle.getPropertyValue("--destructive"))!;
      const destFg = parseColorToRgb(rootStyle.getPropertyValue("--destructive-foreground"))!;
      const popoverBg = parseColorToRgb(rootStyle.getPropertyValue("--popover"))!;
      const mutedFg = parseColorToRgb(rootStyle.getPropertyValue("--muted-foreground"))!;
      expect(contrastRatio(destFg, destBg)).toBeGreaterThanOrEqual(4.5);
      expect(contrastRatio(mutedFg, popoverBg)).toBeGreaterThanOrEqual(4.5);
      expect(rootStyle.getPropertyValue("--destructive-foreground-rgb")).toBe(`${destFg.r} ${destFg.g} ${destFg.b}`);

      const resolved = resolveDocumentRoles(ocean, mode);
      expect(rootStyle.getPropertyValue("--app-theme-error-foreground")).toBe(resolved.errorForeground);

      const mirror = document.querySelector("style[data-custom-theme-remote-mirror]");
      expect(mirror?.textContent).toContain(`--destructive-foreground: ${rootStyle.getPropertyValue("--destructive-foreground")};`);
      expect(mirror?.textContent).toContain(`--destructive-foreground-rgb: ${destFg.r} ${destFg.g} ${destFg.b};`);
    }
  });

  it("supports independent light/dark theme halves, draft preview rollback, and terminal palette extraction", () => {
    const lightDoc = themeDefinitionToDocument(CURATED_THEMES[0]);
    const darkDoc = themeDefinitionToDocument(CURATED_THEMES[2]);
    const settings = {
      ...DEFAULT_APPEARANCE_SETTINGS,
      theme: "system" as const,
      customThemes: [],
      themeHalves: { light: lightDoc.id, dark: darkDoc.id },
    };
    const resolved = resolveActiveThemeChoice(settings);
    expect(resolved.doc?.id).toBe(darkDoc.id);
    expect(resolved.appearance).toBe("dark");

    const termPalette = resolveActiveTerminalPalette(settings);
    expect(termPalette?.background).toMatch(/^#[0-9a-f]{6}$/i);

    setThemeDraftPreview(lightDoc, "light");
    expect(document.documentElement.dataset.theme).toBe("light");
    clearThemeDraftPreview();
    expect(document.documentElement.dataset.theme).toBe("charcoal");

    setPublishedEnvironmentThemes([{ doc: darkDoc, hasBackground: true, backgroundRevision: "png:10:1" }]);
    const envChoice = resolveActiveThemeChoice({
      ...DEFAULT_APPEARANCE_SETTINGS,
      activeCustomThemeId: darkDoc.id,
    });
    expect(envChoice.doc?.id).toBe(darkDoc.id);
  });
});

const full = { version: 1, id: "test-theme", name: "Test", appearance: "dark", colors: { canvas: "#111" } };
function parsed(raw: unknown) {
  const result = parseT3ThemeFile(raw);
  if (!result.ok) throw new Error(JSON.stringify(result.errors));
  return result;
}

describe("pinned T3 ThemeFile boundaries and bridge", () => {
  it.each(["a", "a".repeat(48), "t3-soft", "t3-soft-blue"])("accepts id %s", id => {
    expect(parsed({ ...full, id }).doc.id).toBe(id);
  });
  it.each([
    [{ ...full, version: undefined }, "version"],
    [{ ...full, version: 2 }, "version"],
    [{ ...full, id: "" }, "id"],
    [{ ...full, appearance: undefined }, "appearance"],
    [{ ...full, colors: {} }, "colors"],
    [{ ...full, colors: { foo: "red" } }, "colors.foo"],
    [{ ...full, colors: { canvas: "var(--accent)" } }, "colors.canvas"],
    [{ ...full, variants: { dark: { canvas: "red" } } }, "variants.dark"],
    [{ ...full, variants: { light: { foo: "red" } } }, "variants.light.foo"],
    [{ ...full, collection: { id: "bad id", label: "Title" } }, "collection"],
    [{ ...full, collection: { id: "ok", label: " " } }, "collection"],
    [{ ...full, id: "a".repeat(49) }, "id"],
    [{ ...full, name: "a".repeat(49) }, "name"],
  ])("rejects malformed input with path %s", (input, path) => {
    const result = parseT3ThemeFile(input);
    expect(result.ok).toBe(false);
    if (!result.ok) expect(result.errors.map(e => e.path)).toContain(path);
  });
  it("rejects the exact pinned plus legacy reserved ids for user files", () => {
    expect([...RESERVED_THEME_IDS].sort()).toEqual(["system", "light", "dark", "t3-chat", "grove", "ocean", "ember", "iris", "t3-chat-dark", "t3-grove", "t3-ocean", "t3-ember", "t3-iris", "charcoal", "t3-code"].sort());
    for (const id of RESERVED_THEME_IDS) expect(parseT3ThemeFile({ ...full, id }).ok).toBe(false);
  });
  it("measures CSS in JS UTF-16 code units, not UTF-8 bytes", () => {
    const css = "漢😀".repeat(33333) + "é";
    expect(css.length).toBe(100000);
    expect(parsed({ ...full, css }).doc.css).toBe(css);
    expect(parseT3ThemeFile({ ...full, css: css + "a" }).ok).toBe(false);
  });
  it("separates full, versionless seeded shorthand and old stored documents", () => {
    const shorthand = parsed({ name: "Seed", appearance: "dark", canvas: "#111", accent: "red" });
    expect(shorthand.doc.seed).toBeDefined();
    expect(shorthand.definition.colors.surface).not.toBe(getDefaultThemeColors("dark").surface);
    const old = { version: 1, id: "x".repeat(64), name: "x".repeat(64), base: "dark", tokens: { "--background": "red" } };
    expect(parseLegacyThemeDocument(old)).toMatchObject({ ok: true, doc: { id: old.id, appearance: "dark", colors: { canvas: toCanonicalThemeColor("red") } } });
    expect(parseT3ThemeFile(old).ok).toBe(false);
    expect(parseLegacyThemeDocument(full).ok).toBe(false);
  });
  it.each(["apple-frost", "claude-desktop-dark"])("uses upstream defaults for missing search roles in %s", id => {
    const theme = parsed({ ...full, id, appearance: id === "apple-frost" ? "light" : "dark" });
    const defaults = getDefaultThemeColors(theme.definition.appearance);
    for (const role of THEME_COLOR_ROLES.filter(r => r.startsWith("searchMatch"))) {
      expect(theme.definition.colors[role]).toBe(defaults[role]);
    }
    expect(Object.keys(theme.definition.colors)).toHaveLength(61);
  });
  it("does not regenerate sparse variants even if canvas and accent are present", () => {
    const theme = parsed({ ...full, variants: { light: { canvas: "black", accent: "red" } } });
    expect(theme.definition.variants?.light?.surface).toBe(getDefaultThemeColors("light").surface);
    expect(theme.definition.variants?.light?.text).toBe(getDefaultThemeColors("light").text);
  });
  it("reports unsupported mode rather than returning a dark palette as light", () => {
    const theme = parsed(full);
    expect(getThemeColorsForMode(theme.definition, "light")).toBeNull();
    expect(resolveDocumentRoles(theme.doc, "light")).toEqual(theme.definition.colors);
  });
  it("preserves gallery metadata, roles and compatibility fields through storage and export", () => {
    const theme = parsed({ ...full, author: "Theme Author", description: "A palette", variants: { light: { canvas: "white" } } });
    expect(theme.doc.appearance).toBe("dark");
    expect(theme.doc).not.toHaveProperty("tokens");
    const stored = parseThemeDocument(JSON.parse(JSON.stringify(theme.doc)));
    expect(stored.ok).toBe(true);
    if (!stored.ok) return;
    const exported = JSON.parse(serializeToT3ThemeFile(stored.doc));
    expect(exported.author).toBe("Theme Author");
    expect(exported.description).toBe("A palette");
    expect(exported.variants.light).toBeDefined();
    expect(parsed(exported).definition.colors.canvas).toBe(theme.definition.colors.canvas);
  });
  it("preserves authored low contrast and alpha with explicit RGB/alpha companions", () => {
    const theme = parsed({ ...full, colors: { canvas: "white", text: "white", accent: "transparent", border: "rgb(10 20 30 / 25%)", terminalBackground: "rgb(0 0 0 / 50%)", terminalForeground: "transparent" } });
    const tokens = themeColorsToFerryxTokens(theme.definition.colors);
    expect(tokens["--chat-foreground"]).toBe(theme.definition.colors.text);
    expect(parseThemeColor(tokens["--border"])?.[3]).toBe(.25);
    const companions = themeTokensWithCompanions(tokens);
    expect(companions["--border-alpha"]).toBe("0.25");
    expect(companions["--border-rgb"]).toBe("10, 20, 30");
    expect(companions["--primary-alpha"]).toBe("0");
    expect(themeColorsToTerminalPalette(theme.definition.colors)).toMatchObject({ background: "#808080", foreground: "#ffffff" });
    expect(parseThemeDocument(theme.doc).ok).toBe(true);
  });
  it("normalizes wide-gamut colors without clipping to an sRGB red", () => {
    const p3 = toCanonicalThemeColor("color(display-p3 1 0 0 / 25%)")!;
    expect(p3).toMatch(/^oklch\(/);
    expect(p3).not.toBe(toCanonicalThemeColor("rgb(255 0 0 / 25%)"));
    expect(parseThemeColor(p3)?.[3]).toBe(.25);
  });
  it("applies all 61 --app-theme-* variables, data-theme-id, alpha companions, and glass/contrast vars", () => {
    const alphaTheme = parsed({
      version: 1,
      id: "liquid-parity",
      name: "Liquid Parity",
      appearance: "dark",
      colors: {
        canvas: "#101218cc",
        sidebar: "#14161e80",
        accent: "#409cff",
        border: "#ffffff1a",
      },
      syntax: { dark: { keyword: { color: "#ff79c6", font_style: "italic" } } },
      managed: true,
    });
    saveAppearanceSettings({
      customThemes: [alphaTheme.doc],
      activeCustomThemeId: alphaTheme.doc.id,
      glassOpacity: 62,
      appearanceContrast: 140,
    });
    applyAppearanceSettings(loadAppearanceSettings());

    expect(document.documentElement.dataset.themeId).toBe("liquid-parity");
    expect(document.documentElement.style.getPropertyValue("--glass-opacity")).toBe("62%");
    expect(document.documentElement.style.getPropertyValue("--glass-blur")).toBe("16px");
    expect(document.documentElement.style.getPropertyValue("--appearance-contrast-base")).toBe("100%");
    expect(document.documentElement.style.getPropertyValue("--appearance-contrast-boost")).toBe("40%");
    expect(document.documentElement.style.getPropertyValue("--appearance-contrast-border-boost")).toBe("10%");
    expect(document.documentElement.style.getPropertyValue("--background-alpha")).toBe("0.8");
    expect(document.documentElement.style.getPropertyValue("--sidebar-alpha")).toBe("0.502");
    for (const variable of Object.values(APP_THEME_VARIABLES)) {
      expect(document.documentElement.style.getPropertyValue(variable)).not.toBe("");
    }
    const serialized = serializeToT3ThemeFile(alphaTheme.doc);
    expect(serialized.endsWith("\n")).toBe(true);
    const reparsed = JSON.parse(serialized);
    expect(reparsed).not.toHaveProperty("seed");
    expect(reparsed.managed).toBe(true);
    expect(reparsed.syntax).toEqual({ dark: { keyword: { color: "#ff79c6", font_style: "italic" } } });

    applyAppearanceSettings(DEFAULT_APPEARANCE_SETTINGS);
    expect(document.documentElement.dataset.themeId).toBeUndefined();
    expect(document.documentElement.style.getPropertyValue("--app-theme-accent")).toBe("");
  });
  it("accepts version 1 theme files with omitted id and hashes non-Latin theme names", () => {
    const noId = parsed({
      version: 1,
      name: "Inkgrid",
      appearance: "dark",
      colors: { canvas: "#111318", accent: "#5e6ad2" },
    });
    expect(noId.doc.id).toBe("inkgrid");
    const koA = themeIdFromName("한글 테마");
    const koB = themeIdFromName("다른 테마");
    expect(koA).toMatch(/^theme-[a-z0-9]+$/);
    expect(koA).not.toBe(koB);
    expect(parseT3ThemeFile({ ...full, variants: { light: {} } }).ok).toBe(false);
  });
  describe("contrast setting", () => {
    let palette: HTMLStyleElement;
    beforeEach(() => {
      palette = document.createElement("style");
      palette.textContent = `:root { --background: #000000; --foreground: #c8c8c8; --border: #ffffff12;
          --secondary: #ffffff1a; --secondary-foreground: #c8c8c8; --accent: #202020; --accent-foreground: #c8c8c8;
          --sidebar-accent: #202020; --sidebar-accent-foreground: #c8c8c8;
          --worktree-sidebar-accent: #202020; --worktree-sidebar-accent-foreground: #c8c8c8; }
        :root[data-theme="light"] { --background: #ffffff; --foreground: #646464; }
        .remote-app-root { --background: #000000; --foreground: #646464; }`;
      document.head.appendChild(palette);
    });
    afterEach(() => palette.remove());

    function appliedRule(selector: string) {
      const sheet = document.querySelector<HTMLStyleElement>("style[data-appearance-contrast]")?.sheet;
      return [...(sheet?.cssRules ?? [])].map((entry) => entry as CSSStyleRule).find((entry) => entry.selectorText === selector);
    }
    function applied(selector: string) {
      const rule = appliedRule(selector);
      return {
        foreground: rule?.style.getPropertyValue("--foreground-rgb").trim(),
        priority: rule?.style.getPropertyPriority("--foreground-rgb"),
        borderAlpha: Number(rule?.style.getPropertyValue("--border-alpha")),
      };
    }

    it("moves the text and border tokens of the desktop and remote palettes", () => {
      applyAppearanceSettings({ ...DEFAULT_APPEARANCE_SETTINGS, appearanceContrast: 150 });
      expect(applied(":root").foreground).toBe("228 228 228");
      expect(applied(":root").borderAlpha).toBeGreaterThan(0.15);
      expect(applied(".remote-app-root").foreground).toBe("178 178 178");

      // Recomputed from the palette, not from the previous contrast.
      applyAppearanceSettings({ ...DEFAULT_APPEARANCE_SETTINGS, appearanceContrast: 50 });
      expect(applied(":root").foreground).toBe("100 100 100");
      expect(applied(":root").borderAlpha).toBeLessThan(0.04);

      applyAppearanceSettings({ ...DEFAULT_APPEARANCE_SETTINGS, theme: "light", appearanceContrast: 150 });
      expect(applied(":root").foreground).toBe("50 50 50");

      applyAppearanceSettings(DEFAULT_APPEARANCE_SETTINGS);
      expect(document.querySelector("style[data-appearance-contrast]")).toBeNull();
    });

    it.each(["dark", "light"] as const)("strengthens light text on dark buttons and selected rows in a %s theme", (theme) => {
      applyAppearanceSettings({ ...DEFAULT_APPEARANCE_SETTINGS, theme, appearanceContrast: 150 });
      for (const token of ["--accent-foreground", "--sidebar-accent-foreground", "--worktree-sidebar-accent-foreground"]) {
        expect(appliedRule(":root")?.style.getPropertyValue(`${token}-rgb`).trim(), token).toBe("228 228 228");
      }
    });

    it("judges text on a translucent surface by what shows through it", () => {
      applyAppearanceSettings({ ...DEFAULT_APPEARANCE_SETTINGS, appearanceContrast: 150 });
      expect(appliedRule(":root")?.style.getPropertyValue("--secondary-foreground-rgb").trim()).toBe("228 228 228");
    });

    it("overrides the tokens a custom theme writes inline", () => {
      const doc = parsed({ version: 1, id: "contrast", name: "Contrast", appearance: "dark", colors: { canvas: "#000000", text: "#c8c8c8" } }).doc;
      applyAppearanceSettings({ ...DEFAULT_APPEARANCE_SETTINGS, customThemes: [doc], activeCustomThemeId: doc.id, appearanceContrast: 200 });
      expect(applied(":root")).toMatchObject({ foreground: "255 255 255", priority: "important" });
    });
  });
  it("persists and previews theme background images cleanly", async () => {
    _resetThemeBackgroundStoreForTest();
    const blob = new Blob(["fake-webp-bytes"], { type: "image/webp" });
    const saved = await saveThemeBackground("aurora-watch", blob, { fileName: "aurora-watch.webp" });
    expect(saved.ok).toBe(true);
    const url = await loadThemeBackgroundUrl("aurora-watch");
    expect(url).toBeTruthy();

    const doc = themeDefinitionToDocument(CURATED_THEMES[0]);
    setThemeDraftPreview(doc, "dark", "https://example.invalid/preview.webp");
    applyAppearanceSettings(loadAppearanceSettings());
    expect(document.documentElement.dataset.themeId).toBe("__preview");
    expect(document.documentElement.style.getPropertyValue("--theme-background-image")).toContain("preview.webp");
    clearThemeDraftPreview();

    await deleteThemeBackground("aurora-watch");
    expect(await loadThemeBackgroundUrl("aurora-watch")).toBeNull();
  });
});
