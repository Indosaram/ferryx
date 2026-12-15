import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { describe, expect, it } from "vitest";

import { DEFAULT_APPEARANCE_SETTINGS, loadAppearanceSettings, loadAppearanceSettingsState, saveAppearanceSettings } from "./appearanceSettings";
import { APPEARANCE_SETTINGS_STORAGE_KEY } from "./storageKeys";
import { parseThemeColor, parseLegacyThemeDocument, THEME_TOKEN_ALLOWLIST, type ThemeDocumentV1 } from "./themeDocument";

const valid = {
  version: 1, id: "my-theme", name: "My theme", base: "dark",
  tokens: { "--background": "#123456", "--chat-primary": "#346bf1" },
  css: ".message { color: white; }",
};

function canonicalValid(): ThemeDocumentV1 {
  const result = parseLegacyThemeDocument(valid);
  if (!result.ok) throw new Error(JSON.stringify(result.errors));
  return result.doc;
}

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

function errors(raw: unknown) {
  const result = parseLegacyThemeDocument(raw);
  expect(result.ok).toBe(false);
  if (result.ok) throw new Error("Expected a rejected document");
  return result.errors;
}

describe("themeDocument", () => {
  it("round-trips a valid document through parse, store and load unchanged", () => {
    const parsed = parseLegacyThemeDocument(valid);
    expect(parsed).toMatchObject({ ok: true, doc: { id: valid.id, appearance: "dark" } });
    const storage = memoryStorage();
    saveAppearanceSettings({ customThemes: [canonicalValid()], activeCustomThemeId: valid.id }, storage);
    const migrated = loadAppearanceSettings(storage);
    expect(migrated).toMatchObject({
      theme: "charcoal", activeCustomThemeId: valid.id,
      customThemes: [{ id: valid.id, name: valid.name, appearance: valid.base }],
    });
    expect(migrated.customThemes[0].colors).toBeDefined();
    expect(migrated.customThemes[0].css).toBeUndefined();
    expect(loadAppearanceSettings(storage).customThemes).toEqual(migrated.customThemes);
    expect(loadAppearanceSettingsState(storage).invalidThemes).toEqual([]);
  });

  it("reports every invalid field and token without throwing", () => {
    expect(errors({ version: 1, id: "X", name: "", base: "sepia", tokens: { "--nope": "#fff", "--radius": "2px" } })
      .map(({ path }) => path)).toEqual(["id", "name", "base", "tokens.--nope", "tokens.--radius"]);
  });

  it.each(["--radius-lg", "--chat-primary-rgb", "--ease-out-quart", "--border-alpha", "--unknown"])(
    "rejects non-authorable token %s with a field-level explanation", (token) => {
      expect(errors({ ...valid, tokens: { [token]: "#fff" } })).toEqual([
        { path: `tokens.${token}`, message: expect.any(String) },
      ]);
    },
  );

  it("rejects version 2", () => {
    expect(errors({ ...valid, version: 2 })).toContainEqual({ path: "version", message: expect.any(String) });
  });

  it("enforces id, nonblank name and name length boundaries", () => {
    for (const id of ["a", "UPPER", "-theme", "a".repeat(65)]) expect(errors({ ...valid, id })[0].path).toBe("id");
    for (const name of [" ", "a".repeat(65)]) expect(errors({ ...valid, name })[0].path).toBe("name");
    expect(parseLegacyThemeDocument({ ...valid, id: "a".repeat(64), name: "a".repeat(64) }).ok).toBe(true);
  });

  it("enforces the CSS cap in UTF-8 bytes, including multibyte text", () => {
    expect(parseLegacyThemeDocument({ ...valid, css: "a".repeat(32768) }).ok).toBe(true);
    for (const css of ["a".repeat(32769), "\u00e9".repeat(16385)]) {
      expect(errors({ ...valid, css })[0].path).toBe("css");
    }
  });

  it("reports the token-entry cap in addition to individual invalid keys", () => {
    const tokens = Object.fromEntries(Array.from({ length: 201 }, (_, i) => [`--unknown-${i}`, "#fff"]));
    expect(errors({ ...valid, tokens })).toHaveLength(202);
    expect(errors({ ...valid, tokens })[0].path).toBe("tokens");
  });

  it("set-equals the colour-valued declarations in the two CSS root blocks", () => {
    const css = readFileSync(resolve(process.cwd(), "src/index.css"), "utf8").replace(/\/\*[\s\S]*?\*\//g, "");
    const tokens = new Set<string>();
    for (const block of css.matchAll(/:root(?:\[data-theme="light"\])?\s*\{([^}]+)\}/g)) {
      for (const match of block[1].matchAll(/(--[\w-]+)\s*:\s*([^;]+);/g)) {
        if (/^(?:#[\da-f]+|(?:rgba?|hsla?|oklch)\()/i.test(match[2].trim())) tokens.add(match[1]);
      }
    }
    expect([...THEME_TOKEN_ALLOWLIST].sort()).toEqual([...tokens].sort());
  });

  it.each(["#abc", "#abcd", "#aabbcc", "#aabbccdd", "rgb(1, 2, 3)", "rgba(1, 2, 3, .5)",
    "rgba(1, 2, 3)", "rgb(1, 2, 3, 0.5)", "hsla(240, 100%, 50%)", "hsl(240, 100%, 50%, .5)",
    "rgb(20% 30% 40% / 50%)", "hsl(240 100% 50%)", "hsla(240, 100%, 50%, .8)", "oklch(60% .1 250 / .8)", "red", "rebeccapurple", "transparent", "hwb(240 0% 0% / .5)", "lab(50% 20 -30 / 50%)", "lch(50% 30 270 / .5)", "oklab(.5 .1 -.1 / .5)", "color(srgb .2 .4 .6 / .5)", "color(display-p3 1 0 0 / .5)"])(
    "accepts supported colour syntax %s", (color) => {
      expect(parseLegacyThemeDocument({ ...valid, tokens: { "--background": color } }).ok).toBe(true);
    },
  );

  it.each(["12", "var(--foreground)", "url(https://example.com)", "#12", "rgb(nope)",
    "rgb(1 2 3) trailing", "rgb(1, 2 3)", "hsl(0 50 50)", "oklch(60% .1)", "rgb(1 2 3 / NaN)"])(
    "rejects unsupported or malformed colour %s", (color) => {
      expect(errors({ ...valid, tokens: { "--background": color } })[0].path).toBe("tokens.--background");
    },
  );

  it.each([
    ["rgba(1, 2, 3)", [1, 2, 3, 1]],
    ["rgb(1, 2, 3, 0.5)", [1, 2, 3, .5]],
    ["hsla(240, 100%, 50%)", [0, 0, 255, 1]],
    ["hsl(240, 100%, 50%, .5)", [0, 0, 255, .5]],
    ["rgb(none 2 3)", [0, 2, 3, 1]],
    ["oklch(0.5 none 120)", [99, 99, 99, 1]],
  ])("accepts CSS Color 4 aliases and modern missing components: %s", (input, expected) => {
    expect(parseThemeColor(input as string)).toEqual(expected);
  });

  it.each(["rgb(none, 2, 3)", "rgba(1, 2, 3, none)", "hsl(none, 100%, 50%)", "hsla(240, none, 50%)"])(
    "rejects missing components in legacy comma syntax: %s", (input) => {
      expect(parseThemeColor(input)).toBeNull();
    },
  );

  it("parses colours into numeric RGBA for derived RGB companions", () => {
    expect(parseThemeColor("#abc")).toEqual([170, 187, 204, 1]);
    expect(parseThemeColor("rgb(1 2 3 / 50%)")).toEqual([1, 2, 3, .5]);
    expect(parseThemeColor("hsl(240 100% 50%)")).toEqual([0, 0, 255, 1]);
    expect(parseThemeColor("oklch(100% 0 0)")?.slice(0, 3)).toEqual([255, 255, 255]);
    expect(parseThemeColor("var(--bad)")).toBeNull();
  });

  it.each([null, [], 42, "{}", {}])("returns errors for non-documents: %j", (raw) => {
    expect(() => parseLegacyThemeDocument(raw)).not.toThrow();
    expect(parseLegacyThemeDocument(raw).ok).toBe(false);
  });

  it("rejects wrong field types, non-object tokens and unknown document fields", () => {
    expect(errors({ ...valid, tokens: [], css: 42, surprise: true }).map(({ path }) => path)).toEqual(["surprise", "tokens", "css"]);
    expect(errors({ ...valid, tokens: { "--background": 42 } })[0].path).toBe("tokens.--background");
  });

  it("keeps low-contrast legacy colors for migration instead of rejecting authored colors", () => {
    expect(parseLegacyThemeDocument({ ...valid, tokens: { "--chat-foreground": "#111", "--chat-surface": "#111" } }).ok).toBe(true);
  });

  it("does not require primary fill to contrast against surface", () => {
    expect(parseLegacyThemeDocument({ ...valid, tokens: { "--chat-primary": "#346bf1" } }).ok).toBe(true);
    expect(parseLegacyThemeDocument({ ...valid, base: "light", tokens: {} }).ok).toBe(true);
  });
});

describe("themeDocument appearance persistence diagnostics", () => {
  it("keeps an invalid stored theme and its errors while falling back to built-in", () => {
    const storage = memoryStorage();
    const raw = { ...valid, tokens: { "--radius-lg": "2px" } };
    storage.setItem(APPEARANCE_SETTINGS_STORAGE_KEY, JSON.stringify({ theme: "light", customThemes: [raw], activeCustomThemeId: valid.id }));
    const result = loadAppearanceSettingsState(storage);
    expect(result.settings.activeCustomThemeId).toBeNull();
    expect(result.settings.theme).toBe("light");
    expect(result.invalidThemes).toEqual([{ raw, errors: errors(raw) }]);
    expect(JSON.parse(storage.getItem(APPEARANCE_SETTINGS_STORAGE_KEY)!).invalidThemes).toEqual(result.invalidThemes);
    saveAppearanceSettings({ theme: "light" }, storage);
    expect(loadAppearanceSettingsState(storage).invalidThemes).toEqual(result.invalidThemes);
  });

  it("retains malformed stored JSON verbatim across unrelated settings writes", () => {
    const storage = memoryStorage();
    storage.setItem(APPEARANCE_SETTINGS_STORAGE_KEY, "{broken");
    const result = loadAppearanceSettingsState(storage);
    expect(result.settings).toEqual(DEFAULT_APPEARANCE_SETTINGS);
    expect(result.invalidThemes).toEqual([{ raw: "{broken", errors: [{ path: "$", message: expect.any(String) }] }]);
    saveAppearanceSettings({ theme: "light" }, storage);
    expect(loadAppearanceSettingsState(storage).invalidThemes).toEqual(result.invalidThemes);
  });

  it("retains malformed collections, duplicate ids and invalid themes supplied to save", () => {
    const storage = memoryStorage();
    storage.setItem(APPEARANCE_SETTINGS_STORAGE_KEY, JSON.stringify({ customThemes: "broken" }));
    expect(loadAppearanceSettingsState(storage).invalidThemes[0].raw).toBe("broken");
    storage.clear();
    saveAppearanceSettings({ customThemes: [canonicalValid(), { ...canonicalValid(), name: "Duplicate" }] }, storage);
    expect(loadAppearanceSettingsState(storage).invalidThemes[0].errors[0].path).toBe("id");
    expect(loadAppearanceSettings(storage).customThemes).toMatchObject([{ id: valid.id, name: valid.name, appearance: "dark" }]);
    saveAppearanceSettings({ customThemes: [{ ...canonicalValid(), name: "" }] }, storage);
    expect(loadAppearanceSettingsState(storage).invalidThemes.some(({ raw }) => (raw as ThemeDocumentV1).name === "")).toBe(true);
  });

  it("migrates math, backs up dropped CSS, and clears dangling selection", async () => {
    const storage = memoryStorage();
    const { loadRenderMath } = await import("./paneChatPreferences");
    const raw = JSON.stringify({ customCss: ".message { opacity: .9 }", renderMath: false, activeCustomThemeId: "missing" });
    storage.setItem(APPEARANCE_SETTINGS_STORAGE_KEY, raw);
    expect(loadAppearanceSettings(storage).activeCustomThemeId).toBeNull();
    expect(JSON.parse(storage.getItem(APPEARANCE_SETTINGS_STORAGE_KEY)!)).not.toHaveProperty("customCss");
    expect(loadRenderMath(storage)).toBe(false);
    expect(storage.getItem("ferryx.settings.appearance.legacyBackup")).toBe(raw);
  });
});

describe("CSS Color 4 numerical parity", () => {
  it.each([
    ["rebeccapurple", [102, 51, 153, 1]],
    ["transparent", [0, 0, 0, 0]],
    ["hwb(240 0% 0% / 25%)", [0, 0, 255, .25]],
    ["hwb(0 80% 80%)", [128, 128, 128, 1]],
    ["color(srgb 1 0 0 / .3)", [255, 0, 0, .3]],
    ["color(display-p3 1 0 0 / .3)", [255, 0, 0, .3]],
    ["lab(100 0 0)", [255, 255, 255, 1]],
    ["lch(0 0 0)", [0, 0, 0, 1]],
    ["oklab(1 0 0 / 50%)", [255, 255, 255, .5]],
  ])("parses %s", (input, expected) => {
    expect(parseThemeColor(input as string)).toEqual(expected);
  });
  it.each(["color(srgb .2 .3 .4 / .2 / .3)", "color(display-p3 nope 0 0)", "lab(40% wat 2)", "hwb(20 10 20)", "currentColor", "inherit", "constructor", "rgb(1e999 0 0)"])("rejects malformed literal %s", input => {
    expect(parseThemeColor(input)).toBeNull();
  });
});
