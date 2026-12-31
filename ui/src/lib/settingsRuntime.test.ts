import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { StrictMode, createElement } from "react";

import { act, cleanup, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const terminalIpc = vi.hoisted(() => ({
  getPlatformAccent: vi.fn(),
  setTerminalAppearance: vi.fn(),
  setTerminalThemePalette: vi.fn(),
  listEnvironmentThemes: vi.fn(),
  readEnvironmentThemeBackground: vi.fn(),
}));

vi.mock("./tauri", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./tauri")>();
  return { ...actual, ...terminalIpc };
});

// The browser appearance push is covered by settingsRuntimeBridge.test.ts; keep it quiet here.
vi.mock("./browserTauri", async (importOriginal) => {
  const actual = await importOriginal<typeof import("./browserTauri")>();
  return { ...actual, setBrowserAppearance: vi.fn().mockResolvedValue(undefined) };
});

// The desktop-shell cases subscribe to the native window theme event; no event fires here.
vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({ onThemeChanged: async () => () => undefined }),
}));

import { AppearanceSection } from "../components/settings/AppearanceSection";
import {
  APPEARANCE_SETTINGS_EVENT,
  _resetNativeOsThemeForTest,
  setThemeDraftPreview,
  setPublishedEnvironmentThemes,
  applyAppearanceSettings,
  loadAppearanceSettings,
  loadAppearanceSettingsState,
  resetAppearanceSettings,
  resolveActiveTerminalPalette,
  saveAppearanceSettings,
  useApplyAppearanceSettings,
  type AppearanceSettingsState,
} from "./appearanceSettings";
import {
  loadBrowserSettings,
  normalizeBrowserAddress,
  resetBrowserSettings,
  saveBrowserSettings,
} from "./browserSettings";
import {
  _resetSettingsRuntimeBridgeForTest,
  _flushSettingsRuntimeBridgeForTest,
  installSettingsRuntimeBridge,
} from "./settingsRuntimeBridge";
import { createTerminalProfile, setActiveTerminalProfile } from "./terminalProfiles";
import { TERMINAL_BACKGROUND_STORAGE_KEY } from "./terminalSettings";
import { APPEARANCE_SETTINGS_STORAGE_KEY, APPEARANCE_SETTINGS_LEGACY_BACKUP_KEY } from "./storageKeys";
import { loadRenderMath, PANE_CHAT_RENDER_MATH_STORAGE_KEY } from "./paneChatPreferences";
import { contrastRatio } from "./contrastAudit";
import { parseT3ThemeFile } from "./themePalettes";
import { parseThemeColor } from "./themeDocument";

describe("appearance storage migration", () => {
  it("saves, loads and applies a canonical one-character theme id", () => {
    const parsed = parseT3ThemeFile({ version: 1, id: "x", name: "Short", appearance: "dark", colors: { canvas: "#123456" } });
    if (!parsed.ok) throw new Error(JSON.stringify(parsed.errors));
    saveAppearanceSettings({ customThemes: [parsed.doc], activeCustomThemeId: "x" });
    const loaded = loadAppearanceSettingsState();
    expect(loaded.invalidThemes).toEqual([]);
    expect(loaded.settings.activeCustomThemeId).toBe("x");
    applyAppearanceSettings(loaded.settings);
    expect(parseThemeColor(document.documentElement.style.getPropertyValue("--background"))).toEqual([18, 52, 86, 1]);
    applyAppearanceSettings(resetAppearanceSettings());
  });

  it("applies a migrated 64-character legacy theme without promoting chat CSS", () => {
    const id = "a".repeat(64);
    localStorage.setItem(APPEARANCE_SETTINGS_STORAGE_KEY, JSON.stringify({ activeCustomThemeId: id, customThemes: [{ version: 1, id, name: "Long legacy", base: "dark", tokens: { "--background": "#123456" }, css: ".msg{}" }] }));
    const loaded = loadAppearanceSettingsState();
    expect(loaded.invalidThemes).toEqual([]);
    expect(loaded.settings.legacyCssDropped).toBe(true);
    expect(loaded.settings.customThemes[0].css).toBeUndefined();
    applyAppearanceSettings(loaded.settings);
    expect(document.documentElement.style.getPropertyValue("--background")).toBe(loaded.settings.customThemes[0].colors.canvas);
    expect(document.querySelector("style[data-custom-theme-css]")).toBeNull();
    applyAppearanceSettings(resetAppearanceSettings());
  });

  const legacy64CharWithChatCss = { version: 1, id: "a".repeat(64), name: "Legacy theme", base: "dark", tokens: { "--background": "#123456" }, css: ".msg{}", cssScope: "chat" };
  const invalidV2Theme = { version: 2, id: "invalid", appearance: "dark", colors: { canvas: "red" } };
  const legacyJson = JSON.stringify({ theme: "charcoal", accentColor: "rose", density: "comfortable", renderMath: false, customCss: ".msg{}", themeHalves: { dark: "charcoal", light: "t3-chat" }, customThemes: [legacy64CharWithChatCss, invalidV2Theme] }, null, 2);

  it("backs up verbatim, migrates math first, drops chat CSS and preserves invalid entries idempotently", () => {
    localStorage.setItem(APPEARANCE_SETTINGS_STORAGE_KEY, legacyJson);
    const first = loadAppearanceSettingsState();
    expect(first.settings).toMatchObject({ theme: "charcoal", themeHalves: { dark: "charcoal", light: "t3-chat" }, legacyCssDropped: true });
    expect(first.settings.customThemes[0]).toMatchObject({ id: "a".repeat(64), appearance: "dark", colors: { canvas: expect.any(String) } });
    expect(first.settings.customThemes[0].css).toBeUndefined();
    expect(first.invalidThemes[0].raw).toEqual(invalidV2Theme);
    expect(localStorage.getItem(APPEARANCE_SETTINGS_LEGACY_BACKUP_KEY)).toBe(legacyJson);
    expect(loadRenderMath()).toBe(false);
    const stored = localStorage.getItem(APPEARANCE_SETTINGS_STORAGE_KEY);
    expect(JSON.parse(stored!)).not.toHaveProperty("renderMath");
    const second = loadAppearanceSettingsState();
    expect(second.settings.customThemes).toEqual(first.settings.customThemes);
    expect(second.invalidThemes).toEqual(first.invalidThemes);
    expect(second.settings.legacyCssDropped).toBe(true);
    expect(localStorage.getItem(APPEARANCE_SETTINGS_STORAGE_KEY)).toBe(stored);
    saveAppearanceSettings({ theme: "light" });
    expect(localStorage.getItem(APPEARANCE_SETTINGS_LEGACY_BACKUP_KEY)).toBe(legacyJson);
  });

  it("gives the new math key precedence and retains app CSS", () => {
    localStorage.setItem(PANE_CHAT_RENDER_MATH_STORAGE_KEY, "true");
    localStorage.setItem(APPEARANCE_SETTINGS_STORAGE_KEY, JSON.stringify({ renderMath: false, customThemes: [{ ...legacy64CharWithChatCss, cssScope: "app" }] }));
    expect(loadAppearanceSettings().customThemes[0].css).toBe(".msg{}");
    expect(loadRenderMath()).toBe(true);
  });

  it.each(["t3-chat", "grove", "ocean", "ember", "iris"])("resolves curated %s without allowing user shadowing", id => {
    localStorage.setItem(APPEARANCE_SETTINGS_STORAGE_KEY, JSON.stringify({ activeCustomThemeId: id, customThemes: [{ ...legacy64CharWithChatCss, id }] }));
    const loaded = loadAppearanceSettingsState();
    expect(loaded.settings.activeCustomThemeId).toBe(id);
    expect(loaded.settings.customThemes).toEqual([]);
    expect(loaded.invalidThemes).toHaveLength(1);
  });

  it("leaves malformed input intact", () => {
    localStorage.setItem(APPEARANCE_SETTINGS_STORAGE_KEY, "{broken");
    expect(loadAppearanceSettingsState()).toMatchObject({ settings: { theme: "charcoal" }, invalidThemes: [{ raw: "{broken" }] });
    expect(localStorage.getItem(APPEARANCE_SETTINGS_STORAGE_KEY)).toBe("{broken");
  });

  it("does not rewrite when backup fails under quota or read-only storage", () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const store = { getItem: (key: string) => key === APPEARANCE_SETTINGS_STORAGE_KEY ? legacyJson : null, setItem: vi.fn(() => { throw new Error("quota"); }) } as unknown as Storage;
    expect(loadAppearanceSettingsState(store).settings.customThemes).toHaveLength(1);
    expect(loadRenderMath(store)).toBe(false);
    expect(store.setItem).not.toHaveBeenCalledWith(APPEARANCE_SETTINGS_STORAGE_KEY, expect.anything());
    const unreadable = { getItem: () => { throw new Error("read-only"); } } as unknown as Storage;
    expect(loadAppearanceSettingsState(unreadable).settings.theme).toBe("charcoal");
    warn.mockRestore();
  });
});

afterEach(() => {
  _resetSettingsRuntimeBridgeForTest();
  _resetNativeOsThemeForTest();
  delete (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
  window.history.replaceState(null, "", "/");
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

async function flushTerminal() {
  await act(async () => { await _flushSettingsRuntimeBridgeForTest(); });
}

beforeEach(() => {
  _resetSettingsRuntimeBridgeForTest();
  _resetNativeOsThemeForTest();
  localStorage.clear();
  terminalIpc.getPlatformAccent.mockReset().mockResolvedValue({ hex: null, source: "none" });
  terminalIpc.setTerminalThemePalette.mockReset().mockResolvedValue(null);
  terminalIpc.listEnvironmentThemes.mockReset().mockResolvedValue(null);
  terminalIpc.readEnvironmentThemeBackground.mockReset().mockResolvedValue(null);
  terminalIpc.setTerminalAppearance.mockReset();
  terminalIpc.setTerminalAppearance.mockResolvedValue(null);
  document.documentElement.removeAttribute("data-theme");
});

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (error: Error) => void;
  const promise = new Promise<T>((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
}

function theme(id: string, appearance: "light" | "dark", background: string) {
  const parsed = parseT3ThemeFile({ version: 1, id, name: id, appearance, colors: { canvas: background, terminalBackground: background } });
  if (!parsed.ok) throw new Error(JSON.stringify(parsed.errors));
  return parsed.doc;
}

describe("coordinated runtime acceptance", () => {
  function Watcher() { useApplyAppearanceSettings(); return null; }
  function desktop() { (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {}; }

  it("applies each saved change and preview once with bridge plus StrictMode hook", () => {
    const doc = theme("preview", "light", "#123456");
    installSettingsRuntimeBridge();
    const watcher = render(createElement(StrictMode, null, createElement(Watcher)));
    const writes = vi.spyOn(document.documentElement.style, "setProperty");
    act(() => saveAppearanceSettings({ customThemes: [doc], activeCustomThemeId: doc.id }));
    expect(writes.mock.calls.filter(([name]) => name === "--background")).toHaveLength(1);
    writes.mockClear();
    act(() => setThemeDraftPreview(doc));
    // One restoration of the old value and one injection, not two apply cycles.
    expect(writes.mock.calls.filter(([name, value]) => name === "--background" && value !== null && JSON.stringify(parseThemeColor(value)) === JSON.stringify([18, 52, 86, 1]))).toHaveLength(1);
    watcher.unmount();
    _resetSettingsRuntimeBridgeForTest();
    writes.mockClear();
    saveAppearanceSettings({ theme: "dark" });
    expect(writes).not.toHaveBeenCalled();
  });

  it("standalone hook follows window-local preview without persisting it", () => {
    const mediaListeners = new Set<() => void>();
    vi.stubGlobal("matchMedia", () => ({ matches: false,
      addEventListener: (_: string, listener: () => void) => mediaListeners.add(listener),
      removeEventListener: (_: string, listener: () => void) => mediaListeners.delete(listener),
    }));
    saveAppearanceSettings({ theme: "system" });
    const watcher = render(createElement(StrictMode, null, createElement(Watcher)));
    expect(mediaListeners.size).toBe(1);
    const stored = localStorage.getItem(APPEARANCE_SETTINGS_STORAGE_KEY);
    act(() => setThemeDraftPreview(theme("draft", "light", "#112233")));
    expect(document.documentElement.dataset.theme).toBe("light");
    expect(localStorage.getItem(APPEARANCE_SETTINGS_STORAGE_KEY)).toBe(stored);
    watcher.unmount();
    expect(mediaListeners.size).toBe(0);
    const writes = vi.spyOn(document.documentElement.style, "setProperty");
    setThemeDraftPreview(theme("after-unmount", "dark", "#334455"));
    expect(writes.mock.calls.filter(([name]) => name === "--background")).toHaveLength(1);
    expect(document.documentElement.dataset.theme).toBe("dark");
    const remount = render(createElement(StrictMode, null, createElement(Watcher)));
    writes.mockClear();
    act(() => setThemeDraftPreview(theme("remount-preview", "light", "#556677")));
    expect(writes.mock.calls.filter(([name]) => name === "--background")).toHaveLength(1);
    remount.unmount();
    expect(mediaListeners.size).toBe(0);
  });

  it("serializes appearance and palette so pre-settled B cannot be overwritten by late A", async () => {
    desktop();
    const docA = theme("palette-a", "dark", "#111111");
    const docB = theme("palette-b", "light", "#bbbbbb");
    const settingsA = saveAppearanceSettings({ customThemes: [docA, docB], activeCustomThemeId: docA.id });
    const paletteA = resolveActiveTerminalPalette(settingsA)!;
    const paletteB = resolveActiveTerminalPalette({ ...settingsA, activeCustomThemeId: docB.id })!;
    expect(paletteA).not.toBeNull();
    expect(paletteB).not.toBeNull();
    expect(paletteA).not.toEqual(paletteB);
    const a = deferred<{ theme: { background: string } }>();
    const b = deferred<{ theme: { background: string } }>();
    const pa = deferred<{ theme: { background: string } }>();
    const pb = deferred<{ theme: { background: string } }>();
    const paletteStarted = deferred<void>();
    let cachedPalette: typeof paletteA | null = null;
    terminalIpc.setTerminalAppearance.mockReturnValueOnce(a.promise).mockReturnValueOnce(b.promise);
    terminalIpc.setTerminalThemePalette.mockImplementationOnce(async palette => {
      paletteStarted.resolve();
      const preferences = await pa.promise;
      cachedPalette = palette;
      return preferences;
    }).mockImplementationOnce(async palette => {
      const preferences = await pb.promise;
      cachedPalette = palette;
      return preferences;
    });
    installSettingsRuntimeBridge();
    b.resolve({ theme: { background: paletteB.background } });
    a.resolve({ theme: { background: "#111111" } });
    await paletteStarted.promise;
    saveAppearanceSettings({ activeCustomThemeId: docB.id });
    pb.resolve({ theme: { background: paletteB.background } });
    expect(terminalIpc.setTerminalAppearance.mock.calls).toEqual([["dark"]]);
    pa.resolve({ theme: { background: paletteA.background } });
    await flushTerminal();
    expect(terminalIpc.setTerminalAppearance.mock.calls).toEqual([["dark"], ["light"]]);
    expect(terminalIpc.setTerminalThemePalette.mock.calls).toEqual([[paletteA], [paletteB]]);
    expect(cachedPalette).toEqual(paletteB);
    expect(document.documentElement.style.getPropertyValue("--terminal")).toBe(paletteB.background);
    expect(localStorage.getItem(TERMINAL_BACKGROUND_STORAGE_KEY)).toBe(paletteB.background);
  });

  it("puts the colors of the terminal profile in use over the theme's, and takes them off again", async () => {
    desktop();
    const doc = theme("profile-base", "dark", "#111111");
    const palette = resolveActiveTerminalPalette(saveAppearanceSettings({ customThemes: [doc], activeCustomThemeId: doc.id }))!;
    installSettingsRuntimeBridge();
    await flushTerminal();

    act(() => {
      createTerminalProfile({
        name: "Work",
        colors: { background: "rgb(16, 20, 24)", foreground: null, cursor: "#ff880080", selectionBackground: null },
      });
    });
    await flushTerminal();
    expect(terminalIpc.setTerminalThemePalette).toHaveBeenLastCalledWith({ ...palette, background: "#101418", cursor: "#ff8800" });

    act(() => setActiveTerminalProfile(null));
    await flushTerminal();
    expect(terminalIpc.setTerminalThemePalette).toHaveBeenLastCalledWith(palette);
  });

  it("unchanged focus/visibility snapshots and unrelated published changes never reapply an active custom theme", async () => {
    desktop();
    const doc = theme("local-theme", "dark", "#123456");
    saveAppearanceSettings({ customThemes: [doc], activeCustomThemeId: doc.id });
    let snapshot = { revision: 1, themes: [] as Array<{ id: string; document: typeof doc; hasBackground: boolean; backgroundRevision: string }>, defaultThemeId: null, defaultAppearance: null };
    terminalIpc.listEnvironmentThemes.mockImplementation(async () => snapshot);
    installSettingsRuntimeBridge();
    await terminalIpc.listEnvironmentThemes.mock.results.at(-1)!.value;
    await flushTerminal();
    const published = (await import("./appearanceSettings")).getPublishedEnvironmentThemes();
    const writes = vi.spyOn(document.documentElement.style, "setProperty");
    const clears = vi.spyOn(document.documentElement.style, "removeProperty");
    for (const event of ["focus", "focus", "focus"]) {
      window.dispatchEvent(new Event(event));
      await terminalIpc.listEnvironmentThemes.mock.results.at(-1)!.value;
    }
    vi.spyOn(document, "visibilityState", "get").mockReturnValue("visible");
    document.dispatchEvent(new Event("visibilitychange"));
    await terminalIpc.listEnvironmentThemes.mock.results.at(-1)!.value;
    expect((await import("./appearanceSettings")).getPublishedEnvironmentThemes()).toBe(published);
    const unrelated = theme("unrelated", "light", "#abcdef");
    snapshot = { ...snapshot, revision: 2, themes: [{ id: unrelated.id, document: unrelated, hasBackground: true, backgroundRevision: "2" }] };
    window.dispatchEvent(new Event("focus"));
    await terminalIpc.listEnvironmentThemes.mock.results.at(-1)!.value;
    expect(writes).not.toHaveBeenCalled();
    expect(clears).not.toHaveBeenCalled();
    expect(document.documentElement.dataset.customTheme).toBe(doc.id);
  });

  it("coalesces changes during an in-flight appearance request", async () => {
    desktop();
    const a = deferred<null>();
    terminalIpc.setTerminalAppearance.mockReturnValueOnce(a.promise);
    installSettingsRuntimeBridge();
    saveAppearanceSettings({ theme: "light" });
    saveAppearanceSettings({ theme: "dark" });
    saveAppearanceSettings({ theme: "light" });
    expect(terminalIpc.setTerminalAppearance).toHaveBeenCalledTimes(1);
    a.resolve(null);
    await flushTerminal();
    expect(terminalIpc.setTerminalAppearance.mock.calls).toEqual([["dark"], ["light"]]);
  });

  it("system flips reload wallpaper, discard stale A after A-B-A and retry rejection", async () => {
    desktop();
    const a = theme("wall-a", "dark", "#111111");
    const b = theme("wall-b", "light", "#eeeeee");
    setPublishedEnvironmentThemes([{ doc: a, hasBackground: true }, { doc: b, hasBackground: true }]);
    let light = false;
    let flip = () => {};
    vi.stubGlobal("matchMedia", () => ({ get matches() { return light; }, addEventListener: (_: string, cb: () => void) => { flip = cb; }, removeEventListener: vi.fn() }));
    saveAppearanceSettings({ theme: "system", themeHalves: { dark: a.id, light: b.id } });
    const staleA = deferred<{ dataUrl: string }>();
    const failedA = deferred<never>();
    terminalIpc.readEnvironmentThemeBackground.mockReturnValueOnce(staleA.promise).mockResolvedValueOnce({ dataUrl: "data:B" }).mockReturnValueOnce(failedA.promise).mockResolvedValueOnce({ dataUrl: "data:A-new" });
    installSettingsRuntimeBridge();
    light = true; flip();
    await terminalIpc.readEnvironmentThemeBackground.mock.results[1].value;
    expect(document.documentElement.style.getPropertyValue("--theme-background-image")).toContain("data:B");
    light = false; flip();
    staleA.resolve({ dataUrl: "data:A-stale" });
    await staleA.promise;
    expect(document.documentElement.style.getPropertyValue("--theme-background-image")).not.toContain("stale");
    failedA.reject(new Error("transient"));
    await failedA.promise.catch(() => {});
    expect(document.documentElement.style.getPropertyValue("--theme-background-image")).toBe("");
    flip();
    await terminalIpc.readEnvironmentThemeBackground.mock.results[3].value;
    expect(terminalIpc.readEnvironmentThemeBackground.mock.calls).toEqual([[a.id], [b.id], [a.id], [a.id]]);
    expect(document.documentElement.style.getPropertyValue("--theme-background-image")).toContain("data:A-new");
  });

  it("ws-2 storage events update DOM and wallpaper but never process-wide terminal preferences", async () => {
    desktop();
    window.history.replaceState(null, "", "/?window=ws-2");
    const doc = theme("wall", "light", "#eeeeee");
    setPublishedEnvironmentThemes([{ doc, hasBackground: true }]);
    terminalIpc.readEnvironmentThemeBackground.mockResolvedValue({ dataUrl: "data:wall" });
    installSettingsRuntimeBridge();
    localStorage.setItem(APPEARANCE_SETTINGS_STORAGE_KEY, JSON.stringify({ theme: "light", activeCustomThemeId: doc.id }));
    window.dispatchEvent(new StorageEvent("storage", { key: APPEARANCE_SETTINGS_STORAGE_KEY }));
    await terminalIpc.readEnvironmentThemeBackground.mock.results[0].value;
    expect(document.documentElement.dataset.theme).toBe("light");
    expect(document.documentElement.style.getPropertyValue("--theme-background-image")).toContain("data:wall");
    expect(terminalIpc.setTerminalAppearance).not.toHaveBeenCalled();
    expect(terminalIpc.setTerminalThemePalette).not.toHaveBeenCalled();
    localStorage.setItem(APPEARANCE_SETTINGS_STORAGE_KEY, JSON.stringify({ theme: "dark" }));
    window.dispatchEvent(new StorageEvent("storage", { key: null }));
    expect(document.documentElement.dataset.theme).toBe("dark");
  });

  it("focus and visible refresh respect user ownership, reset re-enables defaults, CLI clear resets environment only", async () => {
    desktop();
    let snapshot = { revision: 1, themes: [], defaultThemeId: null, defaultAppearance: "light" };
    terminalIpc.listEnvironmentThemes.mockImplementation(async () => snapshot);
    installSettingsRuntimeBridge();
    await terminalIpc.listEnvironmentThemes.mock.results.at(-1)!.value;
    expect(loadAppearanceSettings()).toMatchObject({ theme: "light", appearanceSource: "environment" });
    saveAppearanceSettings({ theme: "dark" });
    snapshot = { ...snapshot, revision: 2 };
    window.dispatchEvent(new Event("focus"));
    await terminalIpc.listEnvironmentThemes.mock.results.at(-1)!.value;
    expect(loadAppearanceSettings()).toMatchObject({ theme: "dark", appearanceSource: "user" });
    resetAppearanceSettings();
    expect(loadAppearanceSettings().appearanceSource).toBeUndefined();
    vi.spyOn(document, "visibilityState", "get").mockReturnValue("visible");
    document.dispatchEvent(new Event("visibilitychange"));
    await terminalIpc.listEnvironmentThemes.mock.results.at(-1)!.value;
    expect(loadAppearanceSettings()).toMatchObject({ theme: "light", appearanceSource: "environment" });
    terminalIpc.listEnvironmentThemes.mockResolvedValue({ ...snapshot, revision: 3, defaultAppearance: null });
    window.dispatchEvent(new Event("focus"));
    await terminalIpc.listEnvironmentThemes.mock.results.at(-1)!.value;
    expect(loadAppearanceSettings().appearanceSource).toBeUndefined();
    expect(loadAppearanceSettings().theme).toBe("charcoal");
    saveAppearanceSettings({ theme: "light" });
    window.dispatchEvent(new Event("focus"));
    await terminalIpc.listEnvironmentThemes.mock.results.at(-1)!.value;
    expect(loadAppearanceSettings()).toMatchObject({ theme: "light", appearanceSource: "user" });
    await flushTerminal();
  });

  it("CLI clear with the real serde wire shape (default keys omitted) resets environment-owned appearance only", async () => {
    desktop();
    terminalIpc.listEnvironmentThemes.mockResolvedValue({ themesDir: "/tmp/themes", revision: 1, themes: [], defaultAppearance: "light" });
    installSettingsRuntimeBridge();
    await terminalIpc.listEnvironmentThemes.mock.results.at(-1)!.value;
    expect(loadAppearanceSettings()).toMatchObject({ theme: "light", appearanceSource: "environment" });

    const cleared = { themesDir: "/tmp/themes", revision: 2, themes: [] };
    expect(cleared).not.toHaveProperty("defaultThemeId");
    expect(cleared).not.toHaveProperty("defaultAppearance");
    terminalIpc.listEnvironmentThemes.mockResolvedValue(cleared);
    window.dispatchEvent(new Event("focus"));
    await terminalIpc.listEnvironmentThemes.mock.results.at(-1)!.value;
    expect(localStorage.getItem(APPEARANCE_SETTINGS_STORAGE_KEY)).toBeNull();
    expect(loadAppearanceSettings().appearanceSource).toBeUndefined();
    expect(loadAppearanceSettings().theme).toBe("charcoal");

    saveAppearanceSettings({ theme: "light" });
    terminalIpc.listEnvironmentThemes.mockResolvedValue({ ...cleared, revision: 3 });
    window.dispatchEvent(new Event("focus"));
    await terminalIpc.listEnvironmentThemes.mock.results.at(-1)!.value;
    expect(loadAppearanceSettings()).toMatchObject({ theme: "light", appearanceSource: "user" });
    await flushTerminal();
  });
});

describe("settings runtime contracts", () => {
  it("persists canonical fields without applying legacy accent and density", () => {
    const next = saveAppearanceSettings({ theme: "light" });
    const stored = loadAppearanceSettings();
    expect(stored.theme).toBe("light");

    applyAppearanceSettings(next);
    expect(document.documentElement.dataset.theme).toBe("light");
    expect(document.documentElement.dataset.accent).toBeUndefined();
    expect(document.documentElement.dataset.density).toBeUndefined();
    expect(document.documentElement.style.colorScheme).toBe("light");

    resetAppearanceSettings();
    expect(loadAppearanceSettings()).toMatchObject({ theme: "charcoal" });
  });

  it("applies live appearance updates when useApplyAppearanceSettings is mounted", () => {
    function AppearanceWatcher() {
      useApplyAppearanceSettings();
      return null;
    }
    const { unmount } = render(createElement(AppearanceWatcher));

    act(() => {
      saveAppearanceSettings({ theme: "light" });
    });

    expect(document.documentElement.dataset.theme).toBe("light");
    expect(document.documentElement.dataset.accent).toBeUndefined();
    expect(document.documentElement.dataset.density).toBeUndefined();
    expect(document.documentElement.style.colorScheme).toBe("light");

    unmount();
  });

  it("wires useApplyAppearanceSettings into the App root component", () => {
    const appSource = readFileSync(resolve(__dirname, "../App.tsx"), "utf8");
    expect(appSource).toMatch(/useApplyAppearanceSettings\(\)/);
  });

  it("does not perform DOM text patching or arbitrary div scans in settingsRuntimeBridge", () => {
    const bridgeSource = readFileSync(resolve(__dirname, "./settingsRuntimeBridge.ts"), "utf8");
    expect(bridgeSource).not.toContain(".textContent =");
    expect(bridgeSource).not.toContain('querySelectorAll("div")');
    expect(bridgeSource).not.toContain('querySelectorAll("h2")');
  });

  it("reapplies persisted appearance through the runtime bridge after remount", () => {
    saveAppearanceSettings({ theme: "light" });
    applyAppearanceSettings(loadAppearanceSettings());
    expect(document.documentElement.dataset.theme).toBe("light");

    document.documentElement.removeAttribute("data-theme");

    _resetSettingsRuntimeBridgeForTest();
    installSettingsRuntimeBridge();

    const stored = loadAppearanceSettings();
    expect(stored.theme).toBe("light");
    expect(document.documentElement.dataset.theme).toBe("light");
    expect(document.documentElement.dataset.accent).toBeUndefined();
    expect(document.documentElement.dataset.density).toBeUndefined();
  });

  it("dispatches appearance changes in the same webview", () => {
    let detail: unknown;
    const listener = (event: Event) => {
      detail = (event as CustomEvent).detail;
    };
    window.addEventListener(APPEARANCE_SETTINGS_EVENT, listener, { once: true });
    saveAppearanceSettings({ theme: "light" });
    expect(detail).toMatchObject({ theme: "light" });
  });

  it("uses the configured search provider for address-bar queries", () => {
    saveBrowserSettings({ searchEngine: "brave" });
    expect(normalizeBrowserAddress("rust tauri settings")).toBe(
      "https://search.brave.com/search?q=rust%20tauri%20settings",
    );
    expect(normalizeBrowserAddress("localhost:5173")).toBe("http://localhost:5173");
    expect(normalizeBrowserAddress("example.com/docs")).toBe("https://example.com/docs");
    expect(normalizeBrowserAddress("https://example.com")).toBe("https://example.com");
  });

  it("persists browser zoom and restore preference and resets them", () => {
    saveBrowserSettings({ defaultZoom: 125, restoreTabsOnLaunch: true });
    saveBrowserSettings({ restoreTabsOnLaunch: false });
    expect(loadBrowserSettings()).toMatchObject({ defaultZoom: 125, restoreTabsOnLaunch: false });
    resetBrowserSettings();
    expect(loadBrowserSettings()).toMatchObject({ defaultZoom: 100, restoreTabsOnLaunch: true });
  });

  describe("installSettingsRuntimeBridge", () => {
    beforeEach(() => {
      _resetSettingsRuntimeBridgeForTest();
    });

    it("does not attach a document-wide subtree MutationObserver on documentElement", () => {
      const observeSpy = vi.spyOn(MutationObserver.prototype, "observe");
      installSettingsRuntimeBridge();
      expect(observeSpy).not.toHaveBeenCalledWith(
        document.documentElement,
        expect.objectContaining({ subtree: true }),
      );
    });

    it("re-applies system appearance when OS color scheme flips", () => {
      saveAppearanceSettings({ theme: "system" });
      let mediaCallback: (() => void) | undefined;
      const matchMediaMock = vi.fn().mockImplementation((query: string) => ({
        matches: true,
        media: query,
        addEventListener: (_event: string, cb: () => void) => {
          mediaCallback = cb;
        },
        removeEventListener: vi.fn(),
      }));
      vi.stubGlobal("matchMedia", matchMediaMock);

      installSettingsRuntimeBridge();
      expect(document.documentElement.dataset.theme).toBe("light");

      matchMediaMock.mockImplementation((query: string) => ({
        matches: false,
        media: query,
        addEventListener: vi.fn(),
        removeEventListener: vi.fn(),
      }));

      mediaCallback?.();
      expect(document.documentElement.dataset.theme).toBe("dark");

      vi.unstubAllGlobals();
    });

    describe("terminal appearance push (desktop shell)", () => {
      type MediaStub = { matches: boolean; fire: () => void };

      function stubColorScheme(prefersLight: boolean): MediaStub {
        const listeners: Array<() => void> = [];
        const stub: MediaStub = {
          matches: prefersLight,
          fire: () => listeners.forEach((listener) => listener()),
        };
        vi.stubGlobal("matchMedia", vi.fn().mockImplementation((query: string) => ({
          get matches() {
            return stub.matches;
          },
          media: query,
          addEventListener: (_event: string, cb: () => void) => listeners.push(cb),
          removeEventListener: (_event: string, cb: () => void) => {
            const index = listeners.indexOf(cb);
            if (index >= 0) listeners.splice(index, 1);
          },
        })));
        return stub;
      }

      beforeEach(() => {
        (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
        document.documentElement.style.removeProperty("--terminal");
        return () => {
          delete (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
          _resetSettingsRuntimeBridgeForTest();
          vi.unstubAllGlobals();
        };
      });

      it("pushes light to the terminal when the OS flips to light under system theme", async () => {
        saveAppearanceSettings({ theme: "system" });
        const media = stubColorScheme(false);
        installSettingsRuntimeBridge();
        await flushTerminal();
        expect(terminalIpc.setTerminalAppearance).toHaveBeenLastCalledWith("dark");

        terminalIpc.setTerminalAppearance.mockResolvedValue({ theme: { background: "#fafafa" } });
        media.matches = true;
        media.fire();

        expect(document.documentElement.dataset.theme).toBe("light");
        await flushTerminal();
        expect(terminalIpc.setTerminalAppearance).toHaveBeenLastCalledWith("light");
        await terminalIpc.setTerminalAppearance.mock.results.at(-1)!.value;
        expect(document.documentElement.style.getPropertyValue("--terminal")).toBe("#fafafa");
        expect(localStorage.getItem(TERMINAL_BACKGROUND_STORAGE_KEY)).toBe("#fafafa");
      });

      it("does not push when theme is dark and the OS flips", () => {
        saveAppearanceSettings({ theme: "dark" });
        const media = stubColorScheme(false);
        installSettingsRuntimeBridge();
        expect(terminalIpc.setTerminalAppearance).toHaveBeenCalledTimes(1);
        expect(terminalIpc.setTerminalAppearance).toHaveBeenLastCalledWith("dark");

        media.matches = true;
        media.fire();

        expect(terminalIpc.setTerminalAppearance).toHaveBeenCalledTimes(1);
      });

      it("fixed dark overrides light", async () => {
        saveAppearanceSettings({ theme: "light" });
        stubColorScheme(true);
        installSettingsRuntimeBridge();
        await flushTerminal();
        expect(terminalIpc.setTerminalAppearance).toHaveBeenLastCalledWith("light");

        saveAppearanceSettings({ theme: "dark" });

        await flushTerminal();
        expect(terminalIpc.setTerminalAppearance).toHaveBeenLastCalledWith("dark");
      });

      it("pushes each effective custom base once and returns to built-in dark", async () => {
        stubColorScheme(false);
        installSettingsRuntimeBridge();
        const customThemes = [
          { version: 1 as const, id: "custom-light", name: "Light", appearance: "light" as const, colors: { canvas: "#123456" } },
          { version: 1 as const, id: "custom-dark", name: "Dark", appearance: "dark" as const, colors: { canvas: "#123456" } },
        ];
        function AppearanceWatcher() {
          useApplyAppearanceSettings();
          return null;
        }
        const watcher = render(createElement(AppearanceWatcher));
        act(() => {
          saveAppearanceSettings({ customThemes, activeCustomThemeId: "custom-light" });
        });
        expect(document.documentElement.dataset.theme).toBe("light");
        await flushTerminal();
        expect(terminalIpc.setTerminalAppearance.mock.calls).toEqual([["dark"], ["light"]]);

        watcher.rerender(createElement(AppearanceWatcher));
        act(() => {
          saveAppearanceSettings({ appearanceSource: "user" });
          saveAppearanceSettings({ appearanceSource: "user" });
          saveBrowserSettings({ defaultZoom: 125 });
        });
        await flushTerminal();
        expect(terminalIpc.setTerminalAppearance.mock.calls).toEqual([["dark"], ["light"]]);

        act(() => { saveAppearanceSettings({ activeCustomThemeId: "custom-dark" }); });
        await flushTerminal();
        expect(terminalIpc.setTerminalAppearance.mock.calls).toEqual([["dark"], ["light"], ["dark"]]);
        act(() => { saveAppearanceSettings({ activeCustomThemeId: "custom-light" }); });
        await flushTerminal();
        act(() => { saveAppearanceSettings({ activeCustomThemeId: null, theme: "dark" }); });
        await flushTerminal();
        expect(terminalIpc.setTerminalAppearance.mock.calls).toEqual([
          ["dark"], ["light"], ["dark"], ["light"], ["dark"],
        ]);
        watcher.unmount();
      });

      it("uses the default dark base when a direct appearance event has a theme missing its base", async () => {
        stubColorScheme(false);
        saveAppearanceSettings({ theme: "light" });
        installSettingsRuntimeBridge();
        const settings = {
          ...loadAppearanceSettings(),
          theme: "dark",
          activeCustomThemeId: "missing-base",
          customThemes: [{ version: 1, id: "missing-base", name: "Missing base", colors: { canvas: "#123456" } }],
        } as unknown as AppearanceSettingsState;
        window.dispatchEvent(new CustomEvent(APPEARANCE_SETTINGS_EVENT, { detail: settings }));
        expect(document.documentElement.dataset.theme).toBe("dark");
        await flushTerminal();
        expect(terminalIpc.setTerminalAppearance.mock.calls).toEqual([["light"], ["dark"]]);
        window.dispatchEvent(new CustomEvent(APPEARANCE_SETTINGS_EVENT, { detail: settings }));
        await flushTerminal();
        expect(terminalIpc.setTerminalAppearance.mock.calls).toEqual([["light"], ["dark"]]);
      });

      it("keeps a custom base when the built-in system preference follows an OS flip", () => {
        const media = stubColorScheme(false);
        saveAppearanceSettings({
          theme: "system",
          customThemes: [{ version: 1, id: "custom-light", name: "Light", appearance: "light", colors: { canvas: "#123456" } }],
          activeCustomThemeId: "custom-light",
        });
        installSettingsRuntimeBridge();
        media.matches = true;
        media.fire();
        media.matches = false;
        media.fire();
        expect(document.documentElement.dataset.theme).toBe("light");
        expect(terminalIpc.setTerminalAppearance.mock.calls).toEqual([["light"]]);
      });

      it("keeps the UI working when the terminal appearance push rejects", async () => {
        const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
        terminalIpc.setTerminalAppearance.mockRejectedValue(new Error("daemon unavailable"));
        saveAppearanceSettings({ theme: "system" });
        const media = stubColorScheme(false);
        installSettingsRuntimeBridge();
        await terminalIpc.setTerminalAppearance.mock.results.at(-1)!.value.catch(() => undefined);
        expect(warn).toHaveBeenCalledTimes(1);

        media.matches = true;
        media.fire();

        expect(document.documentElement.dataset.theme).toBe("light");
        expect(terminalIpc.setTerminalAppearance).toHaveBeenLastCalledWith("light");
        await terminalIpc.setTerminalAppearance.mock.results.at(-1)!.value.catch(() => undefined);
        expect(warn).toHaveBeenCalledTimes(2);
        warn.mockRestore();
      });

      it("never pushes outside the desktop shell", () => {
        delete (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
        saveAppearanceSettings({ theme: "system" });
        const media = stubColorScheme(false);
        installSettingsRuntimeBridge();
        media.matches = true;
        media.fire();
        saveAppearanceSettings({ theme: "light" });

        expect(terminalIpc.setTerminalAppearance).not.toHaveBeenCalled();
      });
    });
  });
});

describe("OS system accent color sync", () => {
  const accentProps = [
    "--primary",
    "--primary-rgb",
    "--primary-foreground",
    "--primary-foreground-rgb",
    "--ring",
    "--ring-rgb",
    "--sidebar-primary",
    "--sidebar-primary-rgb",
    "--sidebar-primary-foreground",
    "--sidebar-primary-foreground-rgb",
  ];

  async function flushMicrotasks() {
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });
  }

  it("defaults syncSystemAccent to false and does not query OS accent", () => {
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    expect(loadAppearanceSettings().syncSystemAccent).toBe(false);
    installSettingsRuntimeBridge();
    expect(terminalIpc.getPlatformAccent).not.toHaveBeenCalled();
    expect(document.documentElement.style.getPropertyValue("--primary")).toBe("");
  });

  it("applies contrast-safe OS accent tokens when enabled and clears them when disabled", async () => {
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    terminalIpc.getPlatformAccent.mockResolvedValue({ hex: "#2563eb", source: "macos-control-accent" });
    saveAppearanceSettings({ theme: "dark", syncSystemAccent: true });
    installSettingsRuntimeBridge();
    await flushMicrotasks();

    const style = document.documentElement.style;
    expect(style.getPropertyValue("--primary")).toBe("#2563eb");
    expect(style.getPropertyValue("--primary-rgb")).toBe("37 99 235");
    expect(style.getPropertyValue("--primary-foreground")).toBe("#fafafa");
    expect(style.getPropertyValue("--primary-foreground-rgb")).toBe("250 250 250");
    expect(style.getPropertyValue("--sidebar-primary")).toBe("#2563eb");
    expect(contrastRatio(style.getPropertyValue("--primary-foreground"), style.getPropertyValue("--primary"))).toBeGreaterThanOrEqual(4.5);

    act(() => { saveAppearanceSettings({ syncSystemAccent: false }); });
    for (const prop of accentProps) {
      expect(style.getPropertyValue(prop)).toBe("");
    }
  });

  it("refreshes OS accent on window focus and clears overrides when hex is null", async () => {
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    terminalIpc.getPlatformAccent.mockResolvedValueOnce({ hex: "#facc15", source: "macos-control-accent" });
    saveAppearanceSettings({ theme: "charcoal", syncSystemAccent: true });
    installSettingsRuntimeBridge();
    await flushMicrotasks();

    const style = document.documentElement.style;
    expect(style.getPropertyValue("--primary")).toBe("#facc15");
    expect(style.getPropertyValue("--primary-foreground")).toBe("#0a0a0a");

    terminalIpc.getPlatformAccent.mockResolvedValueOnce({ hex: null, source: "none" });
    act(() => { window.dispatchEvent(new Event("focus")); });
    await flushMicrotasks();

    for (const prop of accentProps) {
      expect(style.getPropertyValue(prop)).toBe("");
    }
  });

  it("shows the refreshed accent in open appearance settings", async () => {
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    terminalIpc.getPlatformAccent.mockResolvedValue({ hex: "#2563eb", source: "macos-control-accent" });
    saveAppearanceSettings({ syncSystemAccent: true });
    installSettingsRuntimeBridge();
    render(createElement(AppearanceSection));
    await flushMicrotasks();
    expect(screen.getByText("#2563eb")).toBeTruthy();

    terminalIpc.getPlatformAccent.mockResolvedValue({ hex: "#facc15", source: "kdeglobals" });
    act(() => { window.dispatchEvent(new Event("focus")); });
    await flushMicrotasks();
    expect(screen.getByText("#facc15")).toBeTruthy();
    expect(screen.getByText("kdeglobals")).toBeTruthy();
    expect(screen.queryByText("#2563eb")).toBeNull();

    act(() => { saveAppearanceSettings({ syncSystemAccent: false }); });
    expect(screen.queryByText("#facc15")).toBeNull();
    cleanup();
  });

  it.each(["missing", "unreadable"])("gives the custom theme its own accent back when the OS accent becomes %s", async (outcome) => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    const first = theme("accent-a", "dark", "#111111");
    const second = theme("accent-b", "dark", "#222222");
    const style = document.documentElement.style;
    const accents = () => accentProps.map((prop) => style.getPropertyValue(prop));
    applyAppearanceSettings(saveAppearanceSettings({ customThemes: [first, second], activeCustomThemeId: second.id }));
    const themed = accents();
    expect(style.getPropertyValue("--primary")).not.toBe("");

    terminalIpc.getPlatformAccent.mockResolvedValue({ hex: "#facc15", source: "kdeglobals" });
    saveAppearanceSettings({ activeCustomThemeId: first.id, syncSystemAccent: true });
    installSettingsRuntimeBridge();
    await flushMicrotasks();
    // Switching themes while the accent is on must not record the accent as the theme's own value.
    act(() => { saveAppearanceSettings({ activeCustomThemeId: second.id }); });
    await flushMicrotasks();
    expect(style.getPropertyValue("--primary")).toBe("#facc15");

    if (outcome === "missing") terminalIpc.getPlatformAccent.mockResolvedValue({ hex: null, source: "none" });
    else terminalIpc.getPlatformAccent.mockRejectedValue(new Error("portal unavailable"));
    act(() => { window.dispatchEvent(new Event("focus")); });
    await flushMicrotasks();
    expect(accents()).toEqual(themed);

    act(() => { saveAppearanceSettings({ activeCustomThemeId: null, customThemes: [], syncSystemAccent: false }); });
    expect(style.getPropertyValue("--primary")).toBe("");
    warn.mockRestore();
  });

  it("handles getPlatformAccent rejection gracefully and clears overrides", async () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    (window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};
    terminalIpc.getPlatformAccent.mockRejectedValueOnce(new Error("portal unavailable"));
    saveAppearanceSettings({ theme: "dark", syncSystemAccent: true });
    installSettingsRuntimeBridge();
    await flushMicrotasks();

    for (const prop of accentProps) {
      expect(document.documentElement.style.getPropertyValue(prop)).toBe("");
    }
    expect(warn).toHaveBeenCalled();
    warn.mockRestore();
  });
});
